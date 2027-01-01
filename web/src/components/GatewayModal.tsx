import {
  forwardRef,
  useCallback,
  useImperativeHandle,
  useRef,
  useState,
  type FormEvent,
} from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  deleteGatewayPeer,
  deleteGatewayPeerPolicy,
  fetchGatewayPeerPolicy,
  fetchGatewayStatus,
  fetchOutboundQueueStatus,
  flushGatewaySpool,
  type GatewayPeerTestResponse,
  type GatewayStatusResponse,
  type MwlQueryResponse,
  type OutboundQueueStatus,
  type PeerEgressPolicy,
  queryGatewayMwl,
  registerGatewayPeer,
  replaceGatewayCallingAes,
  retryOutboundJob,
  testGatewayPeer,
  upsertGatewayPeerPolicy,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface GatewayModalHandle {
  open: () => void;
  refreshIfOpen: () => void;
}

interface GatewayModalProps {
  canAdmin: boolean;
  onStatsRefresh: () => void;
}

export const GatewayModal = forwardRef<GatewayModalHandle, GatewayModalProps>(
  function GatewayModal({ canAdmin, onStatsRefresh }, ref) {
  const gatewayDialogRef = useRef<HTMLDialogElement | null>(null);
  const [gatewayStatus, setGatewayStatus] = useState<GatewayStatusResponse | null>(null);
  const [gatewayLoading, setGatewayLoading] = useState(false);
  const [gatewayError, setGatewayError] = useState<string | null>(null);
  const [gatewayPeerTesting, setGatewayPeerTesting] = useState<Record<string, boolean>>({});
  const [gatewayPeerResults, setGatewayPeerResults] = useState<
    Record<string, GatewayPeerTestResponse>
  >({});
  const [gatewayFlushing, setGatewayFlushing] = useState(false);
  const [gatewayActionStatus, setGatewayActionStatus] = useState<string | null>(null);
  const [gatewayNewPeerAe, setGatewayNewPeerAe] = useState('');
  const [gatewayNewPeerEndpoint, setGatewayNewPeerEndpoint] = useState('');
  const [gatewayPeerSaving, setGatewayPeerSaving] = useState(false);
  const [gatewayPeerDeleting, setGatewayPeerDeleting] = useState<Record<string, boolean>>({});
  const [outboundStatus, setOutboundStatus] = useState<OutboundQueueStatus | null>(null);
  const [outboundRetrying, setOutboundRetrying] = useState<Record<string, boolean>>({});
  const [callingAesInput, setCallingAesInput] = useState('');
  const [callingAesSaving, setCallingAesSaving] = useState(false);
  const [editingPolicyAe, setEditingPolicyAe] = useState<string | null>(null);
  const [policyTransferSyntax, setPolicyTransferSyntax] = useState('');
  const [policyStripPrivate, setPolicyStripPrivate] = useState(false);
  const [policyStripTagsInput, setPolicyStripTagsInput] = useState('');
  const [policyTagOverridesInput, setPolicyTagOverridesInput] = useState('');
  const [policyConfigured, setPolicyConfigured] = useState(false);
  const [policyBusy, setPolicyBusy] = useState(false);
  const [mwlSourceAe, setMwlSourceAe] = useState('');
  const [mwlModality, setMwlModality] = useState('');
  const [mwlDate, setMwlDate] = useState('');
  const [mwlAccession, setMwlAccession] = useState('');
  const [mwlPatientId, setMwlPatientId] = useState('');
  const [mwlBusy, setMwlBusy] = useState(false);
  const [mwlResult, setMwlResult] = useState<MwlQueryResponse | null>(null);


  useDialogBackdropFallback(gatewayDialogRef);

  const loadGatewayStatus = useCallback(async () => {
    setGatewayLoading(true);
    setGatewayError(null);
    try {
      const next = await fetchGatewayStatus();
      setGatewayStatus(next);
      setCallingAesInput(next.dimse_allowed_calling_aes.join(', '));
      setMwlSourceAe((prev) => {
        if (prev && next.peers.some((p) => p.ae_title === prev && p.supports_prefetch)) {
          return prev;
        }
        const firstDimse = next.peers.find((p) => p.supports_prefetch);
        return firstDimse ? firstDimse.ae_title : '';
      });
      void fetchOutboundQueueStatus()
        .then(setOutboundStatus)
        .catch(() => setOutboundStatus(null));
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        setGatewayError(err.message);
      } else {
        setGatewayError(err instanceof Error ? err.message : 'Failed to load gateway status.');
      }
    } finally {
      setGatewayLoading(false);
    }
  }, []);

  const handleSaveCallingAes = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      setGatewayError(null);
      setGatewayActionStatus(null);
      setCallingAesSaving(true);
      try {
        const list = callingAesInput
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        const res = await replaceGatewayCallingAes(list);
        setGatewayActionStatus(
          res.enforced
            ? `Updated calling-AE allowlist (${res.allowed_calling_aes.join(', ')}).`
            : 'Cleared runtime calling-AE allowlist (any calling AE permitted).',
        );
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : 'Failed updating calling-AE allowlist.',
        );
      } finally {
        setCallingAesSaving(false);
      }
    },
    [callingAesInput, loadGatewayStatus],
  );

  const handleOpenPolicyEditor = useCallback(async (aeTitle: string) => {
    setGatewayError(null);
    setGatewayActionStatus(null);
    setEditingPolicyAe(aeTitle);
    setPolicyBusy(true);
    try {
      const resp = await fetchGatewayPeerPolicy(aeTitle);
      setPolicyConfigured(resp.configured);
      setPolicyTransferSyntax(resp.policy.target_transfer_syntax ?? '');
      setPolicyStripPrivate(Boolean(resp.policy.strip_private_tags));
      setPolicyStripTagsInput((resp.policy.strip_tags ?? []).join(', '));
      setPolicyTagOverridesInput(
        Object.entries(resp.policy.tag_overrides ?? {})
          .map(([k, v]) => `${k}=${v}`)
          .join('\n'),
      );
    } catch (err) {
      setGatewayError(
        err instanceof Error ? err.message : `Failed loading policy for ${aeTitle}.`,
      );
    } finally {
      setPolicyBusy(false);
    }
  }, []);

  const handleSavePeerPolicy = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      if (!editingPolicyAe) return;
      setGatewayError(null);
      setGatewayActionStatus(null);
      const tagOverrides: Record<string, string> = {};
      for (const rawLine of policyTagOverridesInput.split('\n')) {
        const line = rawLine.trim();
        if (!line) continue;
        const eqIdx = line.indexOf('=');
        if (eqIdx <= 0) {
          setGatewayError(`Invalid tag override "${line}": expected GGGGEEEE=VALUE.`);
          return;
        }
        tagOverrides[line.slice(0, eqIdx).trim()] = line.slice(eqIdx + 1).trim();
      }
      const stripTags = policyStripTagsInput
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const payload: PeerEgressPolicy = {
        target_transfer_syntax: policyTransferSyntax.trim() || null,
        tag_overrides: tagOverrides,
        strip_tags: stripTags,
        strip_private_tags: policyStripPrivate,
      };
      setPolicyBusy(true);
      try {
        await upsertGatewayPeerPolicy(editingPolicyAe, payload);
        setPolicyConfigured(true);
        setGatewayActionStatus(`Saved egress policy for ${editingPolicyAe}.`);
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : `Failed saving policy for ${editingPolicyAe}.`,
        );
      } finally {
        setPolicyBusy(false);
      }
    },
    [
      editingPolicyAe,
      policyStripPrivate,
      policyStripTagsInput,
      policyTagOverridesInput,
      policyTransferSyntax,
      loadGatewayStatus,
    ],
  );

  const handleDeletePeerPolicy = useCallback(async () => {
    if (!editingPolicyAe) return;
    setGatewayError(null);
    setGatewayActionStatus(null);
    setPolicyBusy(true);
    try {
      await deleteGatewayPeerPolicy(editingPolicyAe);
      setGatewayActionStatus(`Removed egress policy for ${editingPolicyAe}.`);
      setEditingPolicyAe(null);
      await loadGatewayStatus();
    } catch (err) {
      setGatewayError(
        err instanceof Error ? err.message : `Failed removing policy for ${editingPolicyAe}.`,
      );
    } finally {
      setPolicyBusy(false);
    }
  }, [editingPolicyAe, loadGatewayStatus]);

  const handleRetryOutboundJob = useCallback(
    async (jobId: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setOutboundRetrying((prev) => ({ ...prev, [jobId]: true }));
      try {
        await retryOutboundJob(jobId);
        setGatewayActionStatus(`Queued retry for outbound job ${jobId}.`);
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : `Failed retrying outbound job ${jobId}.`,
        );
      } finally {
        setOutboundRetrying((prev) => ({ ...prev, [jobId]: false }));
      }
    },
    [loadGatewayStatus],
  );

  const handleQueryMwl = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      if (!mwlSourceAe.trim()) {
        setGatewayError('Select a DIMSE peer to query MWL.');
        return;
      }
      setGatewayError(null);
      setGatewayActionStatus(null);
      setMwlBusy(true);
      try {
        const res = await queryGatewayMwl({
          source_ae: mwlSourceAe.trim(),
          modality: mwlModality.trim() || undefined,
          scheduled_date: mwlDate.trim() || undefined,
          accession_number: mwlAccession.trim() || undefined,
          patient_id: mwlPatientId.trim() || undefined,
          limit: 50,
        });
        setMwlResult(res);
        setGatewayActionStatus(`MWL query against ${res.source_ae}: ${res.count} item(s).`);
      } catch (err) {
        setGatewayError(err instanceof Error ? err.message : 'MWL query failed.');
      } finally {
        setMwlBusy(false);
      }
    },
    [mwlAccession, mwlDate, mwlModality, mwlPatientId, mwlSourceAe],
  );

  const handleTestGatewayPeer = useCallback(async (aeTitle: string) => {
    setGatewayError(null);
    setGatewayActionStatus(null);
    setGatewayPeerTesting((prev) => ({ ...prev, [aeTitle]: true }));
    try {
      const res = await testGatewayPeer(aeTitle);
      setGatewayPeerResults((prev) => ({ ...prev, [aeTitle]: res }));
      setGatewayActionStatus(
        res.ok
          ? `Peer ${aeTitle}: reachable (${res.latency_ms}ms)`
          : `Peer ${aeTitle}: failed (${res.detail})`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        setGatewayError(err.message);
      } else {
        setGatewayError(err instanceof Error ? err.message : `Failed testing peer ${aeTitle}.`);
      }
    } finally {
      setGatewayPeerTesting((prev) => ({ ...prev, [aeTitle]: false }));
    }
  }, []);

  const handleFlushGatewaySpool = useCallback(
    async (studyUidHash?: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayFlushing(true);
      try {
        const res = await flushGatewaySpool(studyUidHash);
        const noun = res.flushed_studies === 1 ? 'study' : 'studies';
        setGatewayActionStatus(
          `Flushed ${res.flushed_studies} ${noun} (${res.total_sops} SOPs).`,
        );
        await loadGatewayStatus();
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : 'Failed to flush spool.');
        }
      } finally {
        setGatewayFlushing(false);
      }
    },
    [loadGatewayStatus],
  );

  const handleRegisterGatewayPeer = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      const ae = gatewayNewPeerAe.trim();
      const endpoint = gatewayNewPeerEndpoint.trim();
      if (!ae || !endpoint) {
        setGatewayError('AE title and endpoint URI are required.');
        return;
      }
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayPeerSaving(true);
      try {
        const created = await registerGatewayPeer(ae, endpoint);
        setGatewayNewPeerAe('');
        setGatewayNewPeerEndpoint('');
        setGatewayActionStatus(`Registered peer ${created.ae_title} (${created.protocol}).`);
        await loadGatewayStatus();
        void onStatsRefresh();
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : `Failed registering peer ${ae}.`);
        }
      } finally {
        setGatewayPeerSaving(false);
      }
    },
    [gatewayNewPeerAe, gatewayNewPeerEndpoint, loadGatewayStatus],
  );

  const handleDeleteGatewayPeer = useCallback(
    async (aeTitle: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayPeerDeleting((prev) => ({ ...prev, [aeTitle]: true }));
      try {
        await deleteGatewayPeer(aeTitle);
        setGatewayPeerResults((prev) => {
          const next = { ...prev };
          delete next[aeTitle];
          return next;
        });
        setGatewayActionStatus(`Removed peer ${aeTitle}.`);
        await loadGatewayStatus();
        void onStatsRefresh();
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : `Failed removing peer ${aeTitle}.`);
        }
      } finally {
        setGatewayPeerDeleting((prev) => ({ ...prev, [aeTitle]: false }));
      }
    },
    [loadGatewayStatus],
  );

  const openGatewayDialog = useCallback(() => {
    setGatewayActionStatus(null);
    gatewayDialogRef.current?.showModal();
    void loadGatewayStatus();
  }, [loadGatewayStatus]);


    useImperativeHandle(
      ref,
      () => ({
        open: openGatewayDialog,
        refreshIfOpen: () => {
          if (gatewayDialogRef.current?.open) {
            void loadGatewayStatus();
          }
        },
      }),
      [loadGatewayStatus, openGatewayDialog],
    );

    return (
      <dialog
        ref={gatewayDialogRef}
        className="upload-dialog analytics-dialog"
        aria-labelledby="gateway-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <div className="dialog-form">
          <div className="similar-panel-header">
            <h2 id="gateway-dialog-title">Gateway &amp; Spool Observability</h2>
            <div className="header-inspector-actions">
              <button
                type="button"
                className="btn"
                disabled={gatewayLoading}
                onClick={() => void loadGatewayStatus()}
              >
                {gatewayLoading ? 'Refreshing...' : 'Refresh'}
              </button>
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => gatewayDialogRef.current?.close()}
              >
                Close
              </button>
            </div>
          </div>
          <p className="study-meta">
            Zero-PHI live status across the DIMSE SCP listener, durable WAL study spooler, and configured DIMSE / STOW-RS peers.
          </p>

          {gatewayError && (
            <div role="alert" className="tag-error-msg">
              {gatewayError}
            </div>
          )}

          {gatewayActionStatus && (
            <div className="status-banner" role="status" aria-live="polite">
              {gatewayActionStatus}
            </div>
          )}

          {gatewayStatus && (() => {
            const formatBytes = (bytes: number): string => {
              if (bytes >= 1024 * 1024 * 1024) {
                return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
              }
              if (bytes >= 1024 * 1024) {
                return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
              }
              if (bytes >= 1024) {
                return `${(bytes / 1024).toFixed(1)} KiB`;
              }
              return `${bytes} B`;
            };
            const protoLabel = (proto: string): string => {
              switch (proto) {
                case 'dimse_tls':
                  return 'DIMSE TLS';
                case 'stow_rs_tls':
                  return 'STOW-RS TLS';
                case 'stow_rs':
                  return 'STOW-RS';
                default:
                  return 'DIMSE';
              }
            };
            const listenerBadge = !gatewayStatus.dimse_enabled
              ? 'Disabled'
              : gatewayStatus.dimse_mtls_enabled
                ? `DIMSE mTLS :${gatewayStatus.dimse_port}`
                : gatewayStatus.dimse_tls_enabled
                  ? `DIMSE TLS :${gatewayStatus.dimse_port}`
                  : `DIMSE :${gatewayStatus.dimse_port}`;

            return (
              <>
                <div className="analytics-kpis" role="region" aria-label="Gateway KPIs">
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">DIMSE SCP</span>
                    <strong className="analytics-kpi-value">{listenerBadge}</strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Ingest Mode</span>
                    <strong className="analytics-kpi-value">{gatewayStatus.ingest_mode}</strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Spool Buffer</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.spool.enabled
                        ? `${formatBytes(gatewayStatus.spool.inflight_bytes)} / ${formatBytes(gatewayStatus.spool.max_inflight_bytes)}`
                        : 'Direct'}
                    </strong>
                    {gatewayStatus.spool.enabled && (
                      <progress
                        className="gateway-meter"
                        max={100}
                        value={Math.min(100, Math.max(0, gatewayStatus.spool.inflight_utilization_pct))}
                        aria-label={`Spool buffer utilization ${gatewayStatus.spool.inflight_utilization_pct}%`}
                      />
                    )}
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Inflight Studies</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.spool.inflight_studies_count}
                    </strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Active Assocs</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.telemetry.dimse_associations_active}
                    </strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Priors Moved</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.telemetry.prefetch_priors_moved_total}
                    </strong>
                  </div>
                </div>

                <section className="acq-inspector-section" aria-label="Listener and Prefetch Posture">
                  <h3 className="acq-inspector-title">Listener, Security &amp; Prefetch Policy</h3>
                  <dl className="acq-spec-grid">
                    <div className="acq-spec-item">
                      <dt>AE Title</dt>
                      <dd>{gatewayStatus.dimse_ae_title ?? '—'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Strict Called AE</dt>
                      <dd>{gatewayStatus.dimse_strict_ae ? 'Enforced' : 'Permissive'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Inbound TLS / mTLS</dt>
                      <dd>
                        {gatewayStatus.dimse_mtls_enabled
                          ? 'mTLS required'
                          : gatewayStatus.dimse_tls_enabled
                            ? 'TLS enabled'
                            : 'Plaintext'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Outbound TLS</dt>
                      <dd>{gatewayStatus.dimse_outbound_tls_enabled ? 'Enabled' : 'Per-peer URI'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Allowed Calling AEs</dt>
                      <dd>
                        {gatewayStatus.dimse_allowed_calling_aes.length > 0
                          ? gatewayStatus.dimse_allowed_calling_aes.join(', ')
                          : 'Any'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Auto-Prefetch</dt>
                      <dd>
                        {gatewayStatus.prefetch_enabled
                          ? `${gatewayStatus.prefetch_source_ae ?? 'Auto'} (max ${gatewayStatus.prefetch_max_priors}${gatewayStatus.prefetch_lookback_days ? `, ${gatewayStatus.prefetch_lookback_days}d` : ''})`
                          : 'Off'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Associations (OK / Rejected)</dt>
                      <dd>
                        {gatewayStatus.telemetry.dimse_associations_accepted} /{' '}
                        {gatewayStatus.telemetry.dimse_associations_rejected}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Routes / STOW-RS Pushes</dt>
                      <dd>
                        {gatewayStatus.telemetry.study_routes_total} /{' '}
                        {gatewayStatus.telemetry.stow_pushes_total}
                      </dd>
                    </div>
                    {gatewayStatus.spool.enabled && (
                      <>
                        <div className="acq-spec-item">
                          <dt>Spool Debounce</dt>
                          <dd>
                            grace {gatewayStatus.spool.grace_ms}ms · idle{' '}
                            {gatewayStatus.spool.idle_debounce_ms}ms · max{' '}
                            {gatewayStatus.spool.max_study_wait_ms}ms
                          </dd>
                        </div>
                        <div className="acq-spec-item">
                          <dt>Assembled History</dt>
                          <dd>
                            {gatewayStatus.spool.assembled_history_entries} /{' '}
                            {gatewayStatus.spool.max_history_entries}
                          </dd>
                        </div>
                      </>
                    )}
                  </dl>
                </section>

                <div className="gateway-section">
                  <form
                    className="gateway-peer-form"
                    onSubmit={(e) => void handleRegisterGatewayPeer(e)}
                    aria-label="Register runtime gateway peer"
                  >
                    <div className="gateway-peer-field">
                      <label htmlFor="gateway-peer-ae">AE Title</label>
                      <input
                        id="gateway-peer-ae"
                        type="text"
                        value={gatewayNewPeerAe}
                        onChange={(e) => setGatewayNewPeerAe(e.target.value)}
                        placeholder="AI_ROUTER"
                        maxLength={16}
                        disabled={!canAdmin || gatewayPeerSaving}
                      />
                    </div>
                    <div className="gateway-peer-field gateway-peer-field-endpoint">
                      <label htmlFor="gateway-peer-endpoint">Endpoint URI</label>
                      <input
                        id="gateway-peer-endpoint"
                        type="text"
                        value={gatewayNewPeerEndpoint}
                        onChange={(e) => setGatewayNewPeerEndpoint(e.target.value)}
                        placeholder="host:port, tls://host:port, or stows://..."
                        disabled={!canAdmin || gatewayPeerSaving}
                      />
                    </div>
                    <button
                      type="submit"
                      className="btn btn-primary gateway-action-btn"
                      disabled={!canAdmin || gatewayPeerSaving}
                      title={!canAdmin ? 'Requires admin role' : 'Register durable runtime peer'}
                    >
                      {gatewayPeerSaving ? 'Saving...' : 'Add Peer'}
                    </button>
                  </form>
                  <form
                    className="gateway-peer-form"
                    onSubmit={(e) => void handleSaveCallingAes(e)}
                    aria-label="Update allowed calling AE titles"
                  >
                    <div className="gateway-peer-field gateway-peer-field-endpoint">
                      <label htmlFor="gateway-calling-aes">
                        Allowed Calling AEs (comma-separated)
                      </label>
                      <input
                        id="gateway-calling-aes"
                        type="text"
                        value={callingAesInput}
                        onChange={(e) => setCallingAesInput(e.target.value)}
                        placeholder="CT_01, MR_02 (empty allows any)"
                        disabled={!canAdmin || callingAesSaving}
                      />
                    </div>
                    <button
                      type="submit"
                      className="btn gateway-action-btn"
                      disabled={!canAdmin || callingAesSaving}
                      title={!canAdmin ? 'Requires admin role' : 'Save runtime calling-AE allowlist'}
                    >
                      {callingAesSaving ? 'Saving...' : 'Save Calling AEs'}
                    </button>
                  </form>
                  {gatewayStatus.peers.length === 0 ? (
                    <p className="study-meta">
                      No outbound DIMSE or STOW-RS peers configured (<code>--dimse-move-dest</code>).
                    </p>
                  ) : (
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-peers-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-table">
                        <caption id="gateway-peers-caption">
                          Configured Outbound &amp; Prefetch Peers
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">AE / Alias</th>
                            <th scope="col">Protocol</th>
                            <th scope="col">Endpoint</th>
                            <th scope="col">Prefetch</th>
                            <th scope="col">Health</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.peers.map((peer) => {
                            const probe = gatewayPeerResults[peer.ae_title];
                            const isTesting = Boolean(gatewayPeerTesting[peer.ae_title]);
                            return (
                              <tr key={peer.ae_title}>
                                <th scope="row">{peer.ae_title}</th>
                                <td>
                                  <span
                                    className={
                                      peer.tls_enabled
                                        ? 'gateway-proto-badge gateway-proto-tls'
                                        : 'gateway-proto-badge'
                                    }
                                  >
                                    {protoLabel(peer.protocol)}
                                  </span>
                                </td>
                                <td>
                                  <code>{peer.endpoint}</code>
                                </td>
                                <td>{peer.supports_prefetch ? 'Yes' : 'Route only'}</td>
                                <td>
                                  <div className="gateway-peer-health">
                                    <button
                                      type="button"
                                      className="btn gateway-action-btn"
                                      disabled={!canAdmin || isTesting}
                                      title={
                                        !canAdmin
                                          ? 'Requires admin role'
                                          : `Test ${peer.ae_title} connectivity`
                                      }
                                      aria-label={`Test peer ${peer.ae_title}`}
                                      onClick={() => void handleTestGatewayPeer(peer.ae_title)}
                                    >
                                      {isTesting ? 'Testing...' : 'Test'}
                                    </button>
                                    {probe && (
                                      <span
                                        className={
                                          probe.ok
                                            ? 'gateway-probe-badge gateway-probe-ok'
                                            : 'gateway-probe-badge gateway-probe-fail'
                                        }
                                        title={probe.detail}
                                      >
                                        {probe.ok
                                          ? `Pass · ${probe.latency_ms}ms`
                                          : `Fail · ${probe.latency_ms}ms`}
                                      </span>
                                    )}
                                    <button
                                      type="button"
                                      className={
                                        peer.has_egress_policy
                                          ? 'btn gateway-action-btn gateway-policy-active'
                                          : 'btn gateway-action-btn'
                                      }
                                      aria-label={`Edit policy for ${peer.ae_title}`}
                                      onClick={() => void handleOpenPolicyEditor(peer.ae_title)}
                                    >
                                      {peer.has_egress_policy ? 'Policy (On)' : 'Policy'}
                                    </button>
                                    {peer.removable && (
                                      <button
                                        type="button"
                                        className="btn gateway-action-btn gateway-remove-btn"
                                        disabled={
                                          !canAdmin || Boolean(gatewayPeerDeleting[peer.ae_title])
                                        }
                                        title={
                                          !canAdmin
                                            ? 'Requires admin role'
                                            : `Remove runtime peer ${peer.ae_title}`
                                        }
                                        aria-label={`Remove peer ${peer.ae_title}`}
                                        onClick={() => void handleDeleteGatewayPeer(peer.ae_title)}
                                      >
                                        {gatewayPeerDeleting[peer.ae_title]
                                          ? 'Removing...'
                                          : 'Remove'}
                                      </button>
                                    )}
                                  </div>
                                </td>
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    </div>
                  )}
                  {editingPolicyAe && (
                    <section
                      className="gateway-panel-card"
                      aria-label={`Egress policy editor for ${editingPolicyAe}`}
                    >
                      <div className="gateway-panel-header">
                        <h3 className="acq-inspector-title">
                          Egress Policy: {editingPolicyAe}
                        </h3>
                        <button
                          type="button"
                          className="btn gateway-action-btn"
                          onClick={() => setEditingPolicyAe(null)}
                        >
                          Close Policy
                        </button>
                      </div>
                      <form
                        className="gateway-policy-form"
                        onSubmit={(e) => void handleSavePeerPolicy(e)}
                      >
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-policy-ts">Target Transfer Syntax</label>
                          <select
                            id="gateway-policy-ts"
                            value={policyTransferSyntax}
                            onChange={(e) => setPolicyTransferSyntax(e.target.value)}
                            disabled={!canAdmin || policyBusy}
                          >
                            <option value="">Keep original</option>
                            <option value="1.2.840.10008.1.2.1">Explicit VR Little Endian</option>
                            <option value="1.2.840.10008.1.2">Implicit VR Little Endian</option>
                            <option value="1.2.840.10008.1.2.1.99">Deflated Explicit VR LE</option>
                            <option value="1.2.840.10008.1.2.5">RLE Lossless</option>
                          </select>
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-policy-strip-tags">
                            Strip Tags (comma-separated hex)
                          </label>
                          <input
                            id="gateway-policy-strip-tags"
                            type="text"
                            value={policyStripTagsInput}
                            onChange={(e) => setPolicyStripTagsInput(e.target.value)}
                            placeholder="00081010, 00101040"
                            disabled={!canAdmin || policyBusy}
                          />
                        </div>
                        <div className="gateway-peer-field gateway-policy-field-full">
                          <label htmlFor="gateway-policy-overrides">
                            Tag Overrides (one GGGGEEEE=VALUE per line)
                          </label>
                          <textarea
                            id="gateway-policy-overrides"
                            rows={2}
                            value={policyTagOverridesInput}
                            onChange={(e) => setPolicyTagOverridesInput(e.target.value)}
                            placeholder="00080080=ARCHIVE HOSPITAL"
                            disabled={!canAdmin || policyBusy}
                          />
                        </div>
                        <div className="gateway-policy-field-full">
                          <label className="gateway-policy-checkbox" htmlFor="gateway-policy-strip-private">
                            <input
                              id="gateway-policy-strip-private"
                              type="checkbox"
                              checked={policyStripPrivate}
                              onChange={(e) => setPolicyStripPrivate(e.target.checked)}
                              disabled={!canAdmin || policyBusy}
                            />
                            Strip odd-group private tags on egress
                          </label>
                        </div>
                        <div className="gateway-policy-actions gateway-policy-field-full">
                          <button
                            type="submit"
                            className="btn btn-primary gateway-action-btn"
                            disabled={!canAdmin || policyBusy}
                          >
                            {policyBusy ? 'Saving...' : 'Save Policy'}
                          </button>
                          {policyConfigured && (
                            <button
                              type="button"
                              className="btn gateway-action-btn gateway-remove-btn"
                              disabled={!canAdmin || policyBusy}
                              onClick={() => void handleDeletePeerPolicy()}
                            >
                              Remove Policy
                            </button>
                          )}
                        </div>
                      </form>
                    </section>
                  )}
                </div>

                {outboundStatus && (
                  <section className="gateway-section" aria-label="Outbound Writeback Queue">
                    <h3 className="acq-inspector-title">Outbound Writeback Queue</h3>
                    {!outboundStatus.enabled ? (
                      <p className="study-meta">Outbound writeback queue is disabled.</p>
                    ) : (
                      <>
                        <div className="analytics-kpis">
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Pending</span>
                            <strong className="analytics-kpi-value">{outboundStatus.pending}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Retrying</span>
                            <strong className="analytics-kpi-value">{outboundStatus.retrying}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Delivered</span>
                            <strong className="analytics-kpi-value">{outboundStatus.delivered}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Dead Letter</span>
                            <strong className="analytics-kpi-value">{outboundStatus.dead_letter}</strong>
                          </div>
                        </div>
                        {outboundStatus.recent_jobs.length === 0 ? (
                          <p className="study-meta">No outbound writeback jobs recorded.</p>
                        ) : (
                          <div
                            tabIndex={0}
                            role="region"
                            aria-labelledby="gateway-outbound-caption"
                            className="sql-table-wrap responsive-table-wrap scroller"
                          >
                            <table className="sql-table">
                              <caption id="gateway-outbound-caption">
                                Recent Outbound Writeback Jobs (Zero-PHI)
                              </caption>
                              <thead>
                                <tr>
                                  <th scope="col">Job ID</th>
                                  <th scope="col">Study Hash</th>
                                  <th scope="col">Dest AE</th>
                                  <th scope="col">Transport</th>
                                  <th scope="col">State</th>
                                  <th scope="col">Attempts</th>
                                  <th scope="col">Action</th>
                                </tr>
                              </thead>
                              <tbody>
                                {outboundStatus.recent_jobs.map((job) => (
                                  <tr key={job.job_id}>
                                    <th scope="row">
                                      <code>{job.job_id.slice(0, 14)}</code>
                                    </th>
                                    <td>
                                      <code>{job.study_uid_sha256.slice(0, 12)}</code>
                                    </td>
                                    <td>{job.destination_ae}</td>
                                    <td>{job.transport === 'stow_rs' ? 'STOW-RS' : 'C-STORE'}</td>
                                    <td>
                                      <span
                                        className={
                                          job.state === 'dead_letter'
                                            ? 'gateway-state-badge gateway-state-dead-letter'
                                            : job.state === 'delivered'
                                              ? 'gateway-state-badge gateway-state-delivered'
                                              : 'gateway-state-badge'
                                        }
                                        title={job.last_error ?? undefined}
                                      >
                                        {job.state}
                                      </span>
                                    </td>
                                    <td>
                                      {job.attempts} / {job.max_attempts}
                                    </td>
                                    <td>
                                      {job.state === 'dead_letter' ? (
                                        <button
                                          type="button"
                                          className="btn gateway-action-btn"
                                          disabled={!canAdmin || Boolean(outboundRetrying[job.job_id])}
                                          aria-label={`Retry outbound job ${job.job_id}`}
                                          onClick={() => void handleRetryOutboundJob(job.job_id)}
                                        >
                                          {outboundRetrying[job.job_id] ? 'Retrying...' : 'Retry'}
                                        </button>
                                      ) : (
                                        '—'
                                      )}
                                    </td>
                                  </tr>
                                ))}
                              </tbody>
                            </table>
                          </div>
                        )}
                      </>
                    )}
                  </section>
                )}

                <section className="gateway-section" aria-label="Modality Worklist Query">
                  <h3 className="acq-inspector-title">Modality Worklist (MWL) Query</h3>
                  {gatewayStatus.peers.filter((p) => p.supports_prefetch).length === 0 ? (
                    <p className="study-meta">
                      Register a DIMSE peer to execute Modality Worklist C-FIND queries.
                    </p>
                  ) : (
                    <>
                      <form
                        className="gateway-mwl-form"
                        onSubmit={(e) => void handleQueryMwl(e)}
                      >
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-source">Source AE</label>
                          <select
                            id="gateway-mwl-source"
                            value={mwlSourceAe}
                            onChange={(e) => setMwlSourceAe(e.target.value)}
                            disabled={mwlBusy}
                          >
                            {gatewayStatus.peers
                              .filter((p) => p.supports_prefetch)
                              .map((p) => (
                                <option key={p.ae_title} value={p.ae_title}>
                                  {p.ae_title}
                                </option>
                              ))}
                          </select>
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-modality">Modality</label>
                          <input
                            id="gateway-mwl-modality"
                            type="text"
                            value={mwlModality}
                            onChange={(e) => setMwlModality(e.target.value)}
                            placeholder="CT"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-date">Date (YYYYMMDD)</label>
                          <input
                            id="gateway-mwl-date"
                            type="text"
                            value={mwlDate}
                            onChange={(e) => setMwlDate(e.target.value)}
                            placeholder="20261230"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-accession">Accession #</label>
                          <input
                            id="gateway-mwl-accession"
                            type="text"
                            value={mwlAccession}
                            onChange={(e) => setMwlAccession(e.target.value)}
                            placeholder="ACC-123"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-patient">Patient ID</label>
                          <input
                            id="gateway-mwl-patient"
                            type="text"
                            value={mwlPatientId}
                            onChange={(e) => setMwlPatientId(e.target.value)}
                            placeholder="PAT-001"
                            disabled={mwlBusy}
                          />
                        </div>
                        <button
                          type="submit"
                          className="btn btn-primary gateway-action-btn"
                          disabled={mwlBusy}
                        >
                          {mwlBusy ? 'Querying...' : 'Query MWL'}
                        </button>
                      </form>
                      {mwlResult && mwlResult.items.length > 0 && (
                        <div
                          tabIndex={0}
                          role="region"
                          aria-labelledby="gateway-mwl-caption"
                          className="sql-table-wrap responsive-table-wrap scroller"
                        >
                          <table className="sql-table">
                            <caption id="gateway-mwl-caption">
                              MWL Results from {mwlResult.source_ae} ({mwlResult.count})
                            </caption>
                            <thead>
                              <tr>
                                <th scope="col">Patient ID</th>
                                <th scope="col">Accession</th>
                                <th scope="col">Modality</th>
                                <th scope="col">Scheduled</th>
                                <th scope="col">Station AE</th>
                                <th scope="col">Procedure</th>
                              </tr>
                            </thead>
                            <tbody>
                              {mwlResult.items.map((item, idx) => (
                                <tr key={`${item.accession_number ?? ''}-${item.study_uid_sha256 ?? idx}`}>
                                  <th scope="row">{item.patient_id ?? '—'}</th>
                                  <td>{item.accession_number ?? '—'}</td>
                                  <td>{item.modality ?? '—'}</td>
                                  <td>
                                    {item.scheduled_start_date ?? '—'}{' '}
                                    {item.scheduled_start_time ?? ''}
                                  </td>
                                  <td>{item.scheduled_station_ae ?? '—'}</td>
                                  <td>
                                    {item.requested_procedure_description ??
                                      item.scheduled_procedure_step_description ??
                                      '—'}
                                  </td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      )}
                    </>
                  )}
                </section>

                {gatewayStatus.spool.inflight_studies.length > 0 && (
                  <div className="gateway-section">
                    <div className="gateway-inflight-toolbar">
                      <span className="study-meta">
                        {gatewayStatus.spool.inflight_studies.length} inflight{' '}
                        {gatewayStatus.spool.inflight_studies.length === 1 ? 'study' : 'studies'}
                      </span>
                      <button
                        type="button"
                        className="btn gateway-action-btn"
                        disabled={!canAdmin || gatewayFlushing}
                        title={
                          !canAdmin
                            ? 'Requires admin role'
                            : 'Force-assemble all inflight spooled studies now'
                        }
                        onClick={() => void handleFlushGatewaySpool()}
                      >
                        {gatewayFlushing ? 'Flushing...' : 'Flush All'}
                      </button>
                    </div>
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-inflight-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-inflight-table">
                        <caption id="gateway-inflight-caption">
                          Active Inflight Spool Studies (Zero-PHI)
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">Study Hash</th>
                            <th scope="col">SOPs</th>
                            <th scope="col">Assocs</th>
                            <th scope="col">Age / Idle</th>
                            <th scope="col">Calling AEs</th>
                            <th scope="col">Action</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.spool.inflight_studies.map((s) => (
                            <tr key={s.study_uid_sha256}>
                              <th scope="row">
                                <code>{s.study_uid_sha256.slice(0, 16)}</code>
                              </th>
                              <td>{s.sop_count}</td>
                              <td>{s.released ? 'released' : s.active_associations}</td>
                              <td>
                                {s.age_ms}ms / {s.idle_ms}ms
                              </td>
                              <td>{s.calling_aes.join(', ') || '—'}</td>
                              <td>
                                <button
                                  type="button"
                                  className="btn gateway-action-btn"
                                  disabled={!canAdmin || gatewayFlushing}
                                  title={
                                    !canAdmin
                                      ? 'Requires admin role'
                                      : 'Force-assemble this inflight study now'
                                  }
                                  aria-label={`Flush study ${s.study_uid_sha256.slice(0, 16)}`}
                                  onClick={() =>
                                    void handleFlushGatewaySpool(s.study_uid_sha256)
                                  }
                                >
                                  Flush
                                </button>
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </div>
                )}

                <div className="gateway-section">
                  {gatewayStatus.spool.recent_assemblies.length === 0 ? (
                    <p className="study-meta">
                      No recent spool assemblies recorded in this server session.
                    </p>
                  ) : (
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-recent-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-recent-table">
                        <caption id="gateway-recent-caption">
                          Recent Assembled Studies (Zero-PHI)
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">Study Hash</th>
                            <th scope="col">Mode</th>
                            <th scope="col">SOPs</th>
                            <th scope="col">Series</th>
                            <th scope="col">Modalities</th>
                            <th scope="col">Calling AEs</th>
                            <th scope="col">Receives</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.spool.recent_assemblies.map((item) => (
                            <tr key={`${item.study_uid_sha256}-${item.assembled_at_micros}`}>
                              <th scope="row">
                                <code>{item.study_uid_sha256.slice(0, 16)}</code>
                              </th>
                              <td>{item.ingest_mode}</td>
                              <td>{item.sop_count}</td>
                              <td>{item.series_count}</td>
                              <td>{item.modalities.join(', ') || '—'}</td>
                              <td>{item.calling_aes.join(', ') || '—'}</td>
                              <td>
                                {item.receive_count}
                                {item.is_duplicate_resend ? ' (resend)' : ''}
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </div>
              </>
            );
          })()}
        </div>
      </dialog>

    );
  },
);
