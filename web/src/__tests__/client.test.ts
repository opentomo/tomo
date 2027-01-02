import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  apiFetch,
  ApiForbiddenError,
  ApiUnauthorizedError,
  buildAuditLogCsv,
  buildCohortExportUrl,
  buildSearchUrl,
  buildWadoImageId,
  buildWadoRsSeriesMetadataUrl,
  buildWadoUriInstanceUrl,
  buildWsiTileUrl,
  bulkUpdateSeriesTags,
  cancelJob,
  compactDatasets,
  computeVoiRange,
  configureApiClient,
  createFhirTask,
  createMeasurementSrDicom,
  createMeasurementSrDirect,
  createSecondaryCapture,
  createSeriesPresentationState,
  createSeriesRtStruct,
  createStudyKeyObject,
  createWebhookTarget,
  deleteSeries,
  deleteGatewayPeer,
  deleteGatewayPeerPolicy,
  deleteSavedSqlQuery,
  deleteStudy,
  deleteWebhookTarget,
  downloadCohortExport,
  downloadSeriesZip,
  downloadStudyZip,
  fetchAuditLog,
  fetchGatewayPeerPolicy,
  fetchGatewayStatus,
  fetchOutboundQueueStatus,
  flushGatewaySpool,
  fetchDatasetVersions,
  fetchEncapsulatedPdfBlob,
  fetchFhirTasks,
  fetchInferenceModels,
  fetchInstanceWadoMetadata,
  fetchJob,
  fetchJobs,
  fetchKeyObjectDicomBlob,
  fetchSavedSqlQueries,
  fetchSeriesPresentationStates,
  fetchSeriesRtStructs,
  fetchStudyDocuments,
  fetchStudyKeyObjects,
  fetchWebhooks,
  fetchWsiPyramid,
  fetchWsiTileBlob,
  type FrameDescriptor,
  getApiBaseUrl,
  getAuthHeaders,
  getAuthToken,
  getCornerstoneBeforeSendHeaders,
  getCornerstoneWithCredentials,
  getPresetsForModality,
  parseContentDispositionFilename,
  parseTagListInput,
  projectRtPointToPixel,
  prefetchStudyPriors,
  previewDeidPolicy,
  queryGatewayMwl,
  reembedDatasets,
  registerGatewayPeer,
  replaceGatewayCallingAes,
  resetApiClientConfig,
  resolveApiOrigin,
  resolveApiUrl,
  retryOutboundJob,
  routeStudyToPacs,
  runLakehouseSql,
  runRetentionPolicy,
  runSeriesInference,
  saveSqlQuery,
  searchByImage,
  type SegmentationMetadata,
  setAuthToken,
  startCompactJob,
  startReembedJob,
  stowDicomParts,
  testGatewayPeer,
  testWebhookTarget,
  updateSeriesTags,
  uploadDicomFiles,
  uploadSeriesEncapsulatedPdf,
  upsertGatewayPeerPolicy,
} from '../api/client';
import { clampCineFps, nextCineSliceIndex } from '../cornerstone/cine';
import { computeCohortAnalytics } from '../cornerstone/cohortCharts';
import { computeIntensityHistogram, windowRangeFraction } from '../cornerstone/histogram';
import {
  buildSqlCsvContent,
  formatSqlCellValue,
  SQL_LAKEHOUSE_PRESETS,
} from '../api/sqlPresets';
import {
  extractDicomTagRows,
  filterDicomTagRows,
  formatDicomJsonValue,
} from '../cornerstone/dicomTags';
import {
  collectMeasurementsForSeries,
  type CornerstoneAnnotationLike,
  formatMeasurementSummary,
  wrapDicomInMultipartRelated,
} from '../cornerstone/measurements';
import {
  buildSegVolumeLayers,
  compositeSegMasksRgba,
  extractMultipartFirstPart,
  findMatchingSegFrames,
  resliceSegVolumesToCanvasRgba,
} from '../cornerstone/segOverlay';
import { resolveEnhancedFrameMetadata } from '../cornerstone/seriesMapping';
import {
  clampSlabThicknessMm,
  getMprProjectionLabel,
  isSlabProjectionMode,
  MAX_MPR_SLAB_THICKNESS_MM,
  MIN_MPR_SLAB_THICKNESS_MM,
  MPR_PROJECTION_MODES,
} from '../cornerstone/mprProjection';
import {
  BUILT_IN_HANGING_PROTOCOLS,
  getApplicableProtocols,
  matchHangingProtocol,
} from '../cornerstone/hangingProtocols';
import {
  getDefaultVolume3dPreset,
  getVolume3dPresetLabel,
  getVolume3dPresetsForModality,
  VOLUME_3D_PRESETS,
} from '../cornerstone/volume3d';
import {
  collectStudySrSummary,
  extractMeasurementBadges,
  findNearestSliceIndexForZ,
  parseSrReportSections,
} from '../cornerstone/srReport';
import {
  isEditableEventTarget,
  resolveWorkstationShortcut,
} from '../cornerstone/workstationShortcuts';

describe('DICOM Lance API helpers', () => {
  it('computes VOI window/level range safely', () => {
    expect(computeVoiRange(-600, 1500)).toEqual({ lower: -1350, upper: 150 });
    expect(computeVoiRange(40, 0)).toEqual({ lower: 39.5, upper: 40.5 });
  });

  it('builds search URLs cleanly', () => {
    expect(buildSearchUrl('', 'ALL')).toBe('/api/search');
    expect(buildSearchUrl('  spiculated nodule  ', 'ALL')).toBe(
      '/api/search?q=spiculated+nodule',
    );
    expect(buildSearchUrl('frontal', 'MR')).toBe('/api/search?q=frontal&modality=MR');
    expect(buildSearchUrl('spiculated', 'ALL', 'hybrid')).toBe('/api/search?q=spiculated');
    expect(buildSearchUrl('spiculated', 'ALL', 'bm25')).toBe(
      '/api/search?q=spiculated&mode=bm25',
    );
    expect(buildSearchUrl('nodular', 'CT', 'vector')).toBe(
      '/api/search?q=nodular&modality=CT&mode=vector',
    );
    expect(
      buildSearchUrl('nodule', 'CT', 'hybrid', {
        bodyPart: 'CHEST',
        studyDateFrom: '2026-11-01',
        studyDateTo: '2026-11-30',
        patientId: 'PAT-001',
        tag: 'Lung-RADS-4B',
        manufacturer: 'Siemens Healthineers',
        institution: 'Tomo Research Hospital',
        protocol: 'CHEST_LOWDOSE_CONTRAST',
        kernel: 'Br40f',
        maxSliceThicknessMm: '2.5',
        maxCtdiVol: 10,
      }),
    ).toBe(
      '/api/search?q=nodule&modality=CT&body_part=CHEST&study_date_from=2026-11-01&study_date_to=2026-11-30&patient_id=PAT-001&tag=lung-rads-4b&manufacturer=Siemens+Healthineers&institution=Tomo+Research+Hospital&protocol=CHEST_LOWDOSE_CONTRAST&kernel=Br40f&max_slice_thickness_mm=2.5&max_ctdi_vol=10',
    );
    expect(
      buildSearchUrl('', 'ALL', 'hybrid', {
        manufacturer: 'ALL',
        maxSliceThicknessMm: -2,
        maxCtdiVol: 'invalid',
      }),
    ).toBe('/api/search');
  });

  it('constructs WADO-RS Cornerstone imageIds without trailing slashes', () => {
    expect(
      buildWadoImageId('http://127.0.0.1:8090/', '1.2.3', '1.2.3.1', '1.2.3.1.22', 1),
    ).toBe('wadors:http://127.0.0.1:8090/dicomweb/studies/1.2.3/series/1.2.3.1/instances/1.2.3.1.22/frames/1');
  });

  it('projects Enhanced Multi-Frame Shared and Per-Frame Functional Groups', () => {
    const plain = { '00080018': { vr: 'UI', Value: ['1.2.3.1'] } };
    expect(resolveEnhancedFrameMetadata(plain, 1)).toBe(plain);

    const enhanced = {
      '00080018': { vr: 'UI', Value: ['1.2.3.2'] },
      '52009229': {
        vr: 'SQ',
        Value: [
          {
            '00209116': {
              vr: 'SQ',
              Value: [{ '00200037': { vr: 'DS', Value: [1, 0, 0, 0, 1, 0] } }],
            },
            '00289110': {
              vr: 'SQ',
              Value: [
                {
                  '00280030': { vr: 'DS', Value: [0.8, 0.8] },
                  '00180050': { vr: 'DS', Value: [2.5] },
                },
              ],
            },
            '00289145': {
              vr: 'SQ',
              Value: [
                {
                  '00281052': { vr: 'DS', Value: [-1024] },
                  '00281053': { vr: 'DS', Value: [1] },
                },
              ],
            },
          },
        ],
      },
      '52009230': {
        vr: 'SQ',
        Value: [
          {
            '00209113': {
              vr: 'SQ',
              Value: [{ '00200032': { vr: 'DS', Value: [-10, -10, 5] } }],
            },
            '00289132': {
              vr: 'SQ',
              Value: [
                {
                  '00281050': { vr: 'DS', Value: [-600] },
                  '00281051': { vr: 'DS', Value: [1500] },
                },
              ],
            },
          },
          {
            '00209113': {
              vr: 'SQ',
              Value: [{ '00200032': { vr: 'DS', Value: [-10, -10, 7.5] } }],
            },
            '00289132': {
              vr: 'SQ',
              Value: [
                {
                  '00281050': { vr: 'DS', Value: [40] },
                  '00281051': { vr: 'DS', Value: [400] },
                },
              ],
            },
          },
        ],
      },
    };

    const frame2 = resolveEnhancedFrameMetadata(enhanced, 2);
    expect(frame2['00200032']).toEqual({ vr: 'DS', Value: [-10, -10, 7.5] });
    expect(frame2['00200037']).toEqual({ vr: 'DS', Value: [1, 0, 0, 0, 1, 0] });
    expect(frame2['00280030']).toEqual({ vr: 'DS', Value: [0.8, 0.8] });
    expect(frame2['00281050']).toEqual({ vr: 'DS', Value: [40] });
    expect(frame2['00281052']).toEqual({ vr: 'DS', Value: [-1024] });
  });

  it('matches SEG frames, extracts multipart payloads, and composites binary/fractional masks', () => {
    const seg: SegmentationMetadata = {
      seg_series_instance_uid: '1.2.3.99',
      seg_sop_instance_uid: '1.2.3.99.1',
      series_description: 'Nodule SEG',
      segmentation_type: 'BINARY',
      referenced_series_uid: '1.2.3.1',
      rows: 2,
      columns: 2,
      segments: [
        {
          segment_number: 1,
          segment_label: 'Core',
          segment_description: '',
          color_rgba: [239, 68, 68, 200],
        },
        {
          segment_number: 2,
          segment_label: 'Halo',
          segment_description: '',
          color_rgba: [245, 158, 11, 128],
        },
      ],
      frames: [
        {
          seg_frame_number: 1,
          segment_number: 1,
          referenced_sop_instance_uid: '1.2.3.1.23',
          ipp: [0, 0, -25.0],
        },
        {
          seg_frame_number: 2,
          segment_number: 2,
          referenced_sop_instance_uid: null,
          ipp: [0, 0, -25.1],
        },
      ],
    };

    const activeFrame: FrameDescriptor = {
      sop_instance_uid: '1.2.3.1.23',
      sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
      instance_number: 23,
      frame_number: 1,
      slice_sort_index: 22,
      rows: 2,
      columns: 2,
      window_center: -600,
      window_width: 1500,
      slice_location: -25.0,
      ipp_z: -25.0,
      transfer_syntax_uid: '1.2.840.10008.1.2.1',
    };

    const matched = findMatchingSegFrames([seg], activeFrame);
    expect(matched).toHaveLength(2);
    // Halo (segment 2) ordered before Core (segment 1)
    expect(matched[0].segment.segment_number).toBe(2);
    expect(matched[1].segment.segment_number).toBe(1);

    const payload = new Uint8Array([0, 255, 128, 255]);
    const head = new TextEncoder().encode(
      '--seg-bnd\r\nContent-Type: application/octet-stream\r\n\r\n',
    );
    const tail = new TextEncoder().encode('\r\n--seg-bnd--\r\n');
    const full = new Uint8Array(head.length + payload.length + tail.length);
    full.set(head, 0);
    full.set(payload, head.length);
    full.set(tail, head.length + payload.length);
    expect(
      extractMultipartFirstPart('multipart/related; boundary="seg-bnd"', full),
    ).toEqual(payload);

    const rgba = compositeSegMasksRgba(2, 2, [
      { mask: new Uint8Array([0, 255, 0, 255]), colorRgba: [245, 158, 11, 128] },
      { mask: new Uint8Array([0, 0, 255, 255]), colorRgba: [239, 68, 68, 200] },
    ]);
    // px 0: both 0 -> transparent
    expect(Array.from(rgba.slice(0, 4))).toEqual([0, 0, 0, 0]);
    // px 1: halo only
    expect(Array.from(rgba.slice(4, 8))).toEqual([245, 158, 11, 128]);
    // px 2: core only
    expect(Array.from(rgba.slice(8, 12))).toEqual([239, 68, 68, 200]);
    // px 3: core composited over halo has red-dominant blended alpha > 200
    expect(rgba[12]).toBeGreaterThan(235);
    expect(rgba[15]).toBeGreaterThan(200);
  });

  it('manages RAM-only bearer auth headers, de-ID upload query, deleteStudy, and compactDatasets', async () => {
    const fetchSpy = vi.fn(async () =>
      new Response(JSON.stringify({ series_ingested: 1, frames_ingested: 1, study_uids: ['1.2.3'] }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchSpy);

    expect(getAuthToken()).toBeNull();
    expect(getAuthHeaders()).toEqual({});

    setAuthToken('  tok-123  ');
    expect(getAuthToken()).toBe('tok-123');
    expect(getAuthHeaders()).toEqual({ Authorization: 'Bearer tok-123' });

    const file = new File([new Uint8Array([1, 2, 3])], 'sample.dcm', { type: 'application/dicom' });
    await uploadDicomFiles([file], true);
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const [uploadUrl, uploadInit] = fetchSpy.mock.calls[0] as unknown as [string, RequestInit];
    expect(uploadUrl).toBe('/api/ingest/upload?deidentify=true');
    expect(new Headers(uploadInit.headers).get('Authorization')).toBe('Bearer tok-123');

    await deleteStudy('1.2.3');
    const [delUrl, delInit] = fetchSpy.mock.calls[1] as unknown as [string, RequestInit];
    expect(delUrl).toBe('/api/studies/1.2.3');
    expect(delInit.method).toBe('DELETE');

    await compactDatasets({ retain_versions: 1, delete_unverified: true });
    const [cmpUrl, cmpInit] = fetchSpy.mock.calls[2] as unknown as [string, RequestInit];
    expect(cmpUrl).toBe('/api/maintenance/compact');
    expect(cmpInit.method).toBe('POST');

    setAuthToken(null);
    expect(getAuthToken()).toBeNull();
    vi.unstubAllGlobals();
  });

  it('scales SEG overlay opacity monotonically and builds + reslices 3D SEG volumes for MPR', () => {
    const mask = new Uint8Array(4 * 4).fill(1);
    const fullOpacity = compositeSegMasksRgba(
      4,
      4,
      [{ mask, colorRgba: [220, 60, 40, 128] }],
      1.0,
    );
    const halfOpacity = compositeSegMasksRgba(
      4,
      4,
      [{ mask, colorRgba: [220, 60, 40, 128] }],
      0.5,
    );
    expect(fullOpacity[3]).toBeGreaterThan(0);
    expect(halfOpacity[3]).toBeLessThan(fullOpacity[3]);

    const segSeries = '1.2.3.seg';
    const segSop = '1.2.3.seg.sop.1';
    const refSeries = '1.2.3.ct';
    const segMeta: SegmentationMetadata = {
      seg_series_instance_uid: segSeries,
      seg_sop_instance_uid: segSop,
      series_description: 'Test SEG',
      segmentation_type: 'BINARY',
      referenced_series_uid: refSeries,
      rows: 4,
      columns: 4,
      segments: [
        {
          segment_number: 1,
          segment_label: 'Test Core',
          segment_description: 'Solid nodule core',
          color_rgba: [239, 68, 68, 128],
        },
      ],
      frames: [0, 1, 2, 3].map((idx) => ({
        seg_frame_number: idx + 1,
        segment_number: 1,
        referenced_sop_instance_uid: `sop-${idx}`,
        ipp: [0, 0, idx],
      })),
    };

    const ctFrames: FrameDescriptor[] = [0, 1, 2, 3].map((idx) => ({
      sop_instance_uid: `sop-${idx}`,
      sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
      frame_number: 1,
      instance_number: idx + 1,
      slice_sort_index: idx,
      rows: 4,
      columns: 4,
      window_center: 40,
      window_width: 400,
      slice_location: idx,
      ipp_z: idx,
      transfer_syntax_uid: '1.2.840.10008.1.2.1',
    }));

    const solidMask = new Uint8Array(4 * 4).fill(1);
    const masks = new Map<string, Uint8Array>(
      [1, 2, 3, 4].map((frameNum) => [`${segSeries}:${segSop}:${frameNum}`, solidMask]),
    );
    const volumes = buildSegVolumeLayers([segMeta], ctFrames, masks);
    expect(volumes).toHaveLength(1);
    expect(volumes[0].segmentLabel).toBe('Test Core');
    expect(volumes[0].dims).toEqual([4, 4, 4]);
    expect(volumes[0].bbox).toEqual([0, 0, 0, 3, 3, 3]);

    // Axial plane at z = 1.5 across x = [0, 3], y = [0, 3]
    const resliced = resliceSegVolumesToCanvasRgba(
      8,
      8,
      volumes,
      {},
      0.8,
      [0, 0, 1.5],
      [3, 0, 1.5],
      [0, 3, 1.5],
    );
    expect(resliced).not.toBeNull();
    expect(resliced!.rgba[3]).toBeGreaterThan(0);

    // Hiding the segment suppresses all pixels cleanly
    const hiddenResliced = resliceSegVolumesToCanvasRgba(
      8,
      8,
      volumes,
      { 1: true },
      0.8,
      [0, 0, 1.5],
      [3, 0, 1.5],
      [0, 3, 1.5],
    );
    expect(hiddenResliced).toBeNull();
  });

  it('extracts Cornerstone Length/Bidirectional/ROI annotations and wraps STOW-RS DICOM parts', async () => {
    const frames: FrameDescriptor[] = [
      {
        sop_instance_uid: '1.2.3.4.5.1',
        sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
        frame_number: 1,
        instance_number: 1,
        slice_sort_index: 0,
        rows: 192,
        columns: 192,
        window_center: -600,
        window_width: 1500,
        slice_location: -25,
        ipp_z: -25,
        transfer_syntax_uid: '1.2.840.10008.1.2.1',
      },
    ];
    const seriesUid = '1.2.3.4.ct';
    const refId = `wadors:/dicomweb/studies/1.2.3/series/${seriesUid}/instances/1.2.3.4.5.1/frames/1`;
    const annotations: CornerstoneAnnotationLike[] = [
      {
        annotationUID: 'ann-len',
        metadata: { toolName: 'Length', referencedImageId: refId },
        data: {
          label: 'RUL Diameter',
          handles: { points: [[0, 0, -25], [18, 0, -25]] },
          cachedStats: {},
        },
      },
      {
        annotationUID: 'ann-bi',
        metadata: { toolName: 'Bidirectional', referencedImageId: refId },
        data: {
          handles: {
            points: [
              [0, 0, -25],
              [20, 0, -25],
              [10, -5, -25],
              [10, 5, -25],
            ],
          },
          cachedStats: { [`imageId:${seriesUid}`]: { length: 20, width: 10, unit: 'mm' } },
        },
      },
      {
        annotationUID: 'ann-roi',
        metadata: { toolName: 'EllipticalROI', referencedImageId: refId },
        data: {
          handles: { points: [] },
          cachedStats: {
            [`imageId:${seriesUid}`]: { area: 125.4, mean: 42.1, stdDev: 14.8, unit: 'mm2' },
          },
        },
      },
    ];

    const collected = collectMeasurementsForSeries(annotations, seriesUid, frames);
    expect(collected).toHaveLength(3);
    expect(collected[0].length_mm).toBeCloseTo(18, 4);
    expect(collected[0].sop_instance_uid).toBe('1.2.3.4.5.1');
    expect(formatMeasurementSummary(collected[0])).toBe('18.0 mm');
    expect(formatMeasurementSummary(collected[1])).toBe('20.0 × 10.0 mm');
    expect(formatMeasurementSummary(collected[2])).toContain('125.4 mm²');
    expect(formatMeasurementSummary(collected[2])).toContain('Mean 42.1 HU');

    const payload = new Uint8Array([0x00, 0x44, 0x49, 0x43, 0x4d, 0xff]);
    const multipart = wrapDicomInMultipartRelated(payload, 'test-boundary');
    const text = new TextDecoder().decode(multipart);
    expect(text).toContain('--test-boundary\r\nContent-Type: application/dicom');
    expect(text).toContain('--test-boundary--\r\n');

    setAuthToken('secret-tok');
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(payload, {
          status: 200,
          headers: {
            'Content-Type': 'application/dicom',
            'X-DICOM-Series-UID': '2.25.1',
            'X-DICOM-SOP-UID': '2.25.2',
          },
        }),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({ series_ingested: 1, frames_ingested: 1, study_uids: ['1.2.3'] }),
          {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            study_instance_uid: '1.2.3',
            series_instance_uid: '2.25.3',
            sop_instance_uid: '2.25.4',
            sr_text: 'Imaging Measurement Report',
            series_ingested: 1,
            frames_ingested: 1,
            study_uids: ['1.2.3'],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      );
    vi.stubGlobal('fetch', fetchMock);

    const dcm = await createMeasurementSrDicom('1.2.3', seriesUid, {
      measurements: [
        {
          tool: 'Length',
          label: 'A',
          sop_instance_uid: null,
          frame_number: null,
          slice_z_mm: null,
          length_mm: 18,
          width_mm: null,
          area_mm2: null,
          mean_hu: null,
          std_dev_hu: null,
          unit: 'mm',
          points_world: [],
        },
      ],
    });
    expect(dcm).toEqual(payload);
    const hdrs0 = new Headers(fetchMock.mock.calls[0][1].headers);
    expect(hdrs0.get('Accept')).toBe('application/dicom');
    expect(hdrs0.get('Authorization')).toBe('Bearer secret-tok');

    const stowRes = await stowDicomParts([payload]);
    expect(stowRes.series_ingested).toBe(1);
    expect(stowRes.frames_ingested).toBe(1);
    expect(fetchMock.mock.calls[1][0]).toBe('/dicomweb/studies');

    const directRes = await createMeasurementSrDirect('1.2.3', seriesUid, {
      measurements: [
        {
          tool: 'Length',
          label: 'B',
          sop_instance_uid: null,
          frame_number: null,
          slice_z_mm: null,
          length_mm: 12,
          width_mm: null,
          area_mm2: null,
          mean_hu: null,
          std_dev_hu: null,
          unit: 'mm',
          points_world: [],
        },
      ],
    });
    expect(directRes.series_ingested).toBe(1);
    const hdrs2 = new Headers(fetchMock.mock.calls[2][1].headers);
    expect(hdrs2.get('Accept')).toBe('application/json');
  });

  it('selects CT vs MR modality presets cleanly', () => {
    expect(getPresetsForModality('CT').some((p) => p.id === 'lung')).toBe(true);
    expect(getPresetsForModality(undefined).some((p) => p.id === 'lung')).toBe(true);
    const mrPresets = getPresetsForModality('mr');
    expect(mrPresets.some((p) => p.id === 'mr-brain')).toBe(true);
    expect(mrPresets.some((p) => p.id === 'mr-contrast')).toBe(true);
  });

  it('parses structured SR reports and locates nearest z slice index', () => {
    expect(parseSrReportSections('   ')).toEqual([]);
    const parsed = parseSrReportSections(
      'Impression: Spiculated RUL nodule at z = -25.0 mm; Lung-RADS: 4B\nRecommendation: Follow-up CT',
    );
    expect(parsed).toHaveLength(3);
    expect(parsed[0]).toEqual({
      label: 'Impression',
      value: 'Spiculated RUL nodule at z = -25.0 mm',
      sliceZMm: -25.0,
      badges: [],
    });
    expect(parsed[1].label).toBe('Lung-RADS');
    expect(parsed[1].sliceZMm).toBeNull();
    expect(parsed[2].label).toBe('Recommendation');

    const frames = [{ ipp_z: -40 }, { ipp_z: -26 }, { ipp_z: -10 }, { ipp_z: 5 }];
    expect(findNearestSliceIndexForZ(frames, -25)).toBe(1);
    expect(findNearestSliceIndexForZ([], -25)).toBeNull();
    expect(findNearestSliceIndexForZ(frames, Number.NaN)).toBeNull();
  });

  it('resolves workstation shortcuts while respecting modifiers and editable targets', () => {
    const baseCtx = {
      viewMode: 'stack' as const,
      isVolumetric: true,
      hasSegmentations: true,
      hasOpenDrawer: false,
      presetCount: 5,
    };
    expect(resolveWorkstationShortcut('[', {}, baseCtx)).toEqual({ type: 'sliceDelta', delta: -1 });
    expect(resolveWorkstationShortcut(']', {}, baseCtx)).toEqual({ type: 'sliceDelta', delta: 1 });
    expect(resolveWorkstationShortcut('k', {}, baseCtx)).toEqual({ type: 'sliceDelta', delta: -1 });
    expect(resolveWorkstationShortcut('j', {}, baseCtx)).toEqual({ type: 'sliceDelta', delta: 1 });
    expect(resolveWorkstationShortcut('2', {}, baseCtx)).toEqual({ type: 'presetIndex', index: 1 });
    expect(resolveWorkstationShortcut('r', {}, baseCtx)).toEqual({ type: 'resetView' });
    expect(resolveWorkstationShortcut('m', {}, baseCtx)).toEqual({ type: 'toggleViewMode' });
    expect(resolveWorkstationShortcut('s', {}, baseCtx)).toEqual({ type: 'toggleSegOverlay' });
    expect(resolveWorkstationShortcut('h', {}, baseCtx)).toEqual({ type: 'toggleHeaderInspector' });
    expect(resolveWorkstationShortcut('?', {}, baseCtx)).toEqual({ type: 'toggleShortcutsHelp' });
    expect(resolveWorkstationShortcut('Escape', {}, { ...baseCtx, hasOpenDrawer: true })).toEqual({
      type: 'closeDrawer',
    });
    expect(resolveWorkstationShortcut('s', { ctrlKey: true }, baseCtx)).toBeNull();

    const inputEl = document.createElement('input');
    const divEl = document.createElement('div');
    expect(isEditableEventTarget(inputEl)).toBe(true);
    expect(isEditableEventTarget(divEl)).toBe(false);
  });

  it('builds cohort export URLs, parses filenames, and fetches versions/downloads with Bearer auth', async () => {
    expect(
      buildCohortExportUrl({
        scope: 'series',
        format: 'csv',
        modality: 'ALL',
      }),
    ).toBe('/api/export/series?format=csv');

    expect(
      buildCohortExportUrl({
        scope: 'frames',
        format: 'ndjson',
        version: 2,
        modality: 'CT',
        studyUid: '1.2.3.4',
        limit: 50,
      }),
    ).toBe('/api/export/frames?format=ndjson&version=2&modality=CT&study_uid=1.2.3.4&limit=50');

    expect(
      parseContentDispositionFilename(
        'attachment; filename="tomo-frames-v2.ndjson"',
        'fallback.ndjson',
      ),
    ).toBe('tomo-frames-v2.ndjson');
    expect(
      parseContentDispositionFilename('attachment; filename=../../evil/path.csv', 'fallback.csv'),
    ).toBe('path.csv');
    expect(parseContentDispositionFilename(null, 'fallback.csv')).toBe('fallback.csv');

    setAuthToken('secret-tok');
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            series_latest_version: 2,
            frames_latest_version: 3,
            series: [{ version: 2, timestamp: '2026-11-28T20:00:00Z', metadata: {} }],
            frames: [{ version: 3, timestamp: '2026-11-28T20:01:00Z', metadata: {} }],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response('{"study_instance_uid":"1.2.3"}\n', {
          status: 200,
          headers: {
            'Content-Type': 'application/x-ndjson; charset=utf-8',
            'Content-Disposition': 'attachment; filename="tomo-frames-v3.ndjson"',
            'X-Lance-Dataset-Version': '3',
          },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const versions = await fetchDatasetVersions();
    expect(versions.frames_latest_version).toBe(3);
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('Authorization')).toBe(
      'Bearer secret-tok',
    );

    const dl = await downloadCohortExport({
      scope: 'frames',
      format: 'ndjson',
      version: 3,
    });
    expect(dl.filename).toBe('tomo-frames-v3.ndjson');
    expect(dl.datasetVersion).toBe('3');
    expect(dl.contentType).toBe('application/x-ndjson; charset=utf-8');
    expect(dl.blob.size).toBe('{"study_instance_uid":"1.2.3"}\n'.length);
    expect(fetchMock.mock.calls[1][0]).toBe('/api/export/frames?format=ndjson&version=3');
    expect(new Headers(fetchMock.mock.calls[1][1].headers).get('Authorization')).toBe(
      'Bearer secret-tok',
    );
  });

  it('triggers in-place Lance re-embedding with optional study scope, only_stale, and Bearer auth', async () => {
    setAuthToken('secret-tok');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          embedder: 'onnx-multimodal',
          study_uid: '1.2.3.4',
          series_reembedded: 3,
          frames_reembedded: 80,
          series_skipped: 1,
          frames_skipped: 48,
          series_version: 5,
          frames_version: 7,
          duration_ms: 42,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    const report = await reembedDatasets({
      study_uid: '1.2.3.4',
      batch_size: 16,
      only_stale: true,
    });
    expect(report.embedder).toBe('onnx-multimodal');
    expect(report.series_reembedded).toBe(3);
    expect(report.frames_reembedded).toBe(80);
    expect(report.series_skipped).toBe(1);
    expect(report.frames_skipped).toBe(48);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/maintenance/reembed');
    expect(fetchMock.mock.calls[0][1].method).toBe('POST');
    expect(fetchMock.mock.calls[0][1].body).toBe(
      '{"study_uid":"1.2.3.4","batch_size":16,"only_stale":true}',
    );
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('Authorization')).toBe(
      'Bearer secret-tok',
    );
  });

  it('posts multipart image query via searchByImage', async () => {
    setAuthToken('secret-tok');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          embedder: 'local-multimodal-768',
          query: {
            source_kind: 'image',
            width: 64,
            height: 64,
            text_hint: 'nodule',
            modality: 'CT',
          },
          hits: [
            {
              study_instance_uid: '1.2.3',
              series_instance_uid: '1.2.3.1',
              sop_instance_uid: '1.2.3.1.23',
              frame_number: 1,
              slice_sort_index: 22,
              instance_number: 23,
              slice_location: -25.0,
              ipp_z: -25.0,
              modality: 'CT',
              series_description: 'Chest CT',
              patient_name: 'Rivera^Elena',
              similarity: 0.91,
              distance: 0.09,
            },
          ],
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    const file = new File([new Uint8Array([137, 80, 78, 71])], 'slice.png', {
      type: 'image/png',
    });
    const resp = await searchByImage(file, {
      textHint: 'nodule',
      modality: 'CT',
      limit: 6,
    });
    expect(resp.embedder).toBe('local-multimodal-768');
    expect(resp.hits).toHaveLength(1);
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/search/by-image');
    expect(init.method).toBe('POST');
    expect(init.body).toBeInstanceOf(FormData);
    const fd = init.body as FormData;
    expect(fd.get('text_hint')).toBe('nodule');
    expect(fd.get('modality')).toBe('CT');
    expect(fd.get('limit')).toBe('6');
    expect(new Headers(init.headers).get('Authorization')).toBe('Bearer secret-tok');
  });

  it('manages async maintenance job lifecycle helpers with Bearer auth', async () => {
    setAuthToken('job-tok');
    const mockJob = {
      id: 'job-000001',
      kind: 'reembed',
      status: 'running',
      created_at_ms: 1,
      started_at_ms: 2,
      finished_at_ms: null,
      progress: { phase: 'embedding_frames', completed: 4, total: 8, percent: 50 },
      result: null,
      error: null,
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify(mockJob), {
          status: 202,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ ...mockJob, id: 'job-000002', kind: 'compact' }), {
          status: 202,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ jobs: [mockJob], active_count: 1 }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(mockJob), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ ...mockJob, status: 'cancelled' }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const rJob = await startReembedJob({ only_stale: true, batch_size: 16 });
    expect(rJob.id).toBe('job-000001');
    expect(fetchMock.mock.calls[0][0]).toBe('/api/maintenance/reembed?async=true');
    expect(fetchMock.mock.calls[0][1].body).toBe('{"only_stale":true,"batch_size":16}');

    const cJob = await startCompactJob({ retain_versions: 2 });
    expect(cJob.id).toBe('job-000002');
    expect(fetchMock.mock.calls[1][0]).toBe('/api/maintenance/compact?async=true');

    const listed = await fetchJobs(10);
    expect(listed.active_count).toBe(1);
    expect(fetchMock.mock.calls[2][0]).toBe('/api/jobs?limit=10');

    const single = await fetchJob('job-000001');
    expect(single.progress.percent).toBe(50);
    expect(fetchMock.mock.calls[3][0]).toBe('/api/jobs/job-000001');

    const cancelled = await cancelJob('job-000001');
    expect(cancelled.status).toBe('cancelled');
    expect(fetchMock.mock.calls[4][0]).toBe('/api/jobs/job-000001/cancel');
    expect(fetchMock.mock.calls[4][1].method).toBe('POST');
  });

  it('builds tag-filtered cohort export URLs and PUTs series cohort tags', async () => {
    expect(
      buildCohortExportUrl({
        scope: 'series',
        format: 'csv',
        tag: 'Baseline',
      }),
    ).toBe('/api/export/series?format=csv&tag=baseline');

    setAuthToken('tag-tok');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          study_instance_uid: '1.2.3',
          series_instance_uid: '1.2.3.1',
          cohort_tags: ['baseline', 'lung-rads-4b'],
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    const res = await updateSeriesTags('1.2.3', '1.2.3.1', ['lung-rads-4b', 'baseline']);
    expect(res.cohort_tags).toEqual(['baseline', 'lung-rads-4b']);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/studies/1.2.3/series/1.2.3.1/tags');
    expect(fetchMock.mock.calls[0][1].method).toBe('PUT');
    expect(fetchMock.mock.calls[0][1].body).toBe('{"tags":["lung-rads-4b","baseline"]}');
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('Authorization')).toBe(
      'Bearer tag-tok',
    );
  });

  it('parses comma/pipe/whitespace tag inputs and POSTs bulk tag updates', async () => {
    expect(parseTagListInput('')).toEqual([]);
    expect(parseTagListInput(' Lung-RADS , BASELINE | lung-rads  ml_v1 ')).toEqual([
      'baseline',
      'lung-rads',
      'ml_v1',
    ]);

    setAuthToken('bulk-tok');
    const mockReport = {
      series_matched: 2,
      series_updated: 2,
      series_missing: 0,
      series_version: 5,
      added_tags: ['ml-cohort'],
      removed_tags: ['draft'],
    };
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(JSON.stringify(mockReport), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);

    const report = await bulkUpdateSeriesTags({
      series: [
        { study_instance_uid: '1.2.3', series_instance_uid: '1.2.3.1' },
        { study_instance_uid: '1.2.4', series_instance_uid: '1.2.4.1' },
      ],
      add_tags: ['ml-cohort'],
      remove_tags: ['draft'],
    });
    expect(report).toEqual(mockReport);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/tags/bulk');
    expect(fetchMock.mock.calls[0][1].method).toBe('POST');
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('Authorization')).toBe(
      'Bearer bulk-tok',
    );
  });

  it('throws ApiForbiddenError on 403 without clearing the in-memory token', async () => {
    setAuthToken('reader-token');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({ error: 'forbidden: requires admin role (authenticated as read)' }),
        { status: 403, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    await expect(apiFetch('/api/audit')).rejects.toThrowError(
      new ApiForbiddenError('forbidden: requires admin role (authenticated as read)'),
    );
    expect(getAuthToken()).toBe('reader-token');
  });

  it('fetches verified audit log tails and downloads study ZIP archives', async () => {
    setAuthToken('admin-tok');
    const mockAudit = {
      enabled: true,
      path: '/data/audit.ndjson',
      chain_valid: true,
      total_entries: 1,
      entries: [
        {
          seq: 1,
          timestamp_unix_ms: 1700000000000,
          event: 'study_archive_export',
          outcome: 'ok',
          actor_role: 'read',
          actor_fingerprint: 'tok:abcdef123456',
          details: { study_instance_uid: '1.2.3' },
          prev_hash: '0'.repeat(64),
          entry_hash: 'a'.repeat(64),
        },
      ],
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify(mockAudit), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(new Uint8Array([0x50, 0x4b, 0x05, 0x06]), {
          status: 200,
          headers: {
            'Content-Type': 'application/zip',
            'Content-Disposition': 'attachment; filename="tomo-study-1.2.3.zip"',
          },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const report = await fetchAuditLog(50);
    expect(report.chain_valid).toBe(true);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/audit?limit=50');

    const zip = await downloadStudyZip('1.2.3');
    expect(zip.filename).toBe('tomo-study-1.2.3.zip');
    expect(zip.blob.size).toBe(4);
    expect(fetchMock.mock.calls[1][0]).toBe('/api/studies/1.2.3/archive.zip');
  });

  it('routes studies to configured PACS destinations via POST /api/studies/{uid}/route', async () => {
    setAuthToken('annotate-tok');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          study_instance_uid: '1.2.3',
          series_instance_uid: null,
          destination_ae: 'PACS_ARCHIVE',
          instances_total: 48,
          instances_sent: 48,
          instances_failed: 0,
          status: 'ok',
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    const report = await routeStudyToPacs('1.2.3', { destination_ae: 'PACS_ARCHIVE' });
    expect(report.instances_sent).toBe(48);
    expect(report.status).toBe('ok');
    expect(fetchMock.mock.calls[0][0]).toBe('/api/studies/1.2.3/route');
    expect(fetchMock.mock.calls[0][1]?.method).toBe('POST');
  });

  it('previews and applies study retention via POST /api/maintenance/retention', async () => {
    setAuthToken('admin-tok');
    const fetchMock = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          dry_run: true,
          cutoff_date: '20250101',
          excluded_tags: ['validated'],
          matched_studies: 1,
          protected_by_tags: 2,
          deleted_studies: 0,
          deleted_series: 0,
          deleted_frames: 0,
          compacted: false,
          candidates: [
            {
              study_instance_uid: '1.2.3',
              patient_id: 'PAT-001',
              study_date: '20240101',
              modalities: ['CT'],
              series_count: 1,
              frame_count: 24,
            },
          ],
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );
    vi.stubGlobal('fetch', fetchMock);

    const report = await runRetentionPolicy({
      older_than_date: '2025-01-01',
      exclude_tags: ['validated'],
      dry_run: true,
    });
    expect(report.matched_studies).toBe(1);
    expect(report.protected_by_tags).toBe(2);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/maintenance/retention');
    expect(fetchMock.mock.calls[0][1]?.method).toBe('POST');
  });

  it('fetches PS3.18 instance metadata, deletes a single series, and formats/filters DICOM tags', async () => {
    setAuthToken('admin-tok');
    const sampleDoc = {
      '00280010': { vr: 'US', Value: [512] },
      '00100010': { vr: 'PN', Value: [{ Alphabetic: 'Rivera^Elena' }] },
      '00080060': { vr: 'CS', Value: ['CT'] },
      '00620002': { vr: 'SQ', Value: [{ '00620005': { vr: 'LO', Value: ['Nodule'] } }] },
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify([sampleDoc]), {
          status: 200,
          headers: { 'Content-Type': 'application/dicom+json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            study_instance_uid: '1.2.3',
            series_instance_uid: '1.2.3.4',
            series_deleted: 1,
            frames_deleted: 16,
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      );
    vi.stubGlobal('fetch', fetchMock);

    const docs = await fetchInstanceWadoMetadata('1.2.3', '1.2.3.4', '1.2.3.4.5');
    expect(docs).toHaveLength(1);
    expect(fetchMock.mock.calls[0][0]).toBe(
      '/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5/metadata',
    );
    expect(new Headers(fetchMock.mock.calls[0][1].headers).get('Accept')).toBe(
      'application/dicom+json',
    );

    const rows = extractDicomTagRows(docs[0]);
    expect(rows.map((r) => r.rawTag)).toEqual([
      '00080060',
      '00100010',
      '00280010',
      '00620002',
    ]);
    expect(rows[1]).toEqual({
      tag: '(0010,0010)',
      rawTag: '00100010',
      vr: 'PN',
      keyword: 'PatientName',
      value: 'Rivera^Elena',
    });
    expect(rows[3].value).toBe('[1 sequence item]');
    expect(formatDicomJsonValue({ vr: 'OB', BulkDataURI: '/bulk/1' })).toBe(
      '[BulkDataURI: /bulk/1]',
    );
    expect(filterDicomTagRows(rows, 'patientname')).toHaveLength(1);
    expect(filterDicomTagRows(rows, '512')[0].keyword).toBe('Rows');

    const del = await deleteSeries('1.2.3', '1.2.3.4');
    expect(del.series_deleted).toBe(1);
    expect(del.frames_deleted).toBe(16);
    expect(fetchMock.mock.calls[1][0]).toBe('/api/studies/1.2.3/series/1.2.3.4');
    expect(fetchMock.mock.calls[1][1]?.method).toBe('DELETE');
  });

  it('downloads de-identified study and series ZIP archives via ?deidentify=true', async () => {
    setAuthToken('read-tok');
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(new Uint8Array([0x50, 0x4b, 0x05, 0x06]), {
          status: 200,
          headers: {
            'Content-Type': 'application/zip',
            'Content-Disposition': 'attachment; filename="tomo-study-2.25.999-deid.zip"',
          },
        }),
      )
      .mockResolvedValueOnce(
        new Response(new Uint8Array([0x50, 0x4b, 0x05, 0x06]), {
          status: 200,
          headers: {
            'Content-Type': 'application/zip',
            'Content-Disposition': 'attachment; filename="tomo-series-2.25.888-deid.zip"',
          },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const studyDeid = await downloadStudyZip('1.2.3', { deidentify: true });
    expect(studyDeid.filename).toBe('tomo-study-2.25.999-deid.zip');
    expect(fetchMock.mock.calls[0][0]).toBe('/api/studies/1.2.3/archive.zip?deidentify=true');

    const seriesDeid = await downloadSeriesZip('1.2.3', '1.2.3.1', { deidentify: true });
    expect(seriesDeid.filename).toBe('tomo-series-2.25.888-deid.zip');
    expect(fetchMock.mock.calls[1][0]).toBe(
      '/api/studies/1.2.3/series/1.2.3.1/archive.zip?deidentify=true',
    );
  });

  it('executes read-only DataFusion SQL via POST /api/sql and formats CSV exports', async () => {
    setAuthToken('read-tok');
    const mockSql = {
      columns: [
        { name: 'modality', data_type: 'Utf8' },
        { name: 'frames', data_type: 'Int64' },
      ],
      rows: [
        ['CT', 64],
        ['MR', 48],
      ],
      row_count: 2,
      truncated: false,
      elapsed_ms: 4,
      series_version: null,
      frames_version: null,
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify(mockSql), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ error: 'statement DROP is not permitted' }), {
          status: 400,
          headers: { 'Content-Type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const res = await runLakehouseSql({
      sql: SQL_LAKEHOUSE_PRESETS[0].sql,
      max_rows: 500,
    });
    expect(res.row_count).toBe(2);
    expect(res.rows[0]).toEqual(['CT', 64]);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/sql');
    expect(fetchMock.mock.calls[0][1]?.method).toBe('POST');

    await expect(runLakehouseSql({ sql: 'DROP TABLE dicom_series' })).rejects.toThrow(
      'statement DROP is not permitted',
    );

    expect(SQL_LAKEHOUSE_PRESETS.length).toBeGreaterThanOrEqual(4);
    expect(formatSqlCellValue(null)).toBe('NULL');
    expect(formatSqlCellValue(42)).toBe('42');
    const csv = buildSqlCsvContent(res.columns, [['CT, Chest', null]]);
    expect(csv).toBe('modality,frames\n"CT, Chest",\n');
  });

  it('supports MPR projection helpers, SR quantitative badges, and WADO URL builders', () => {
    expect(MPR_PROJECTION_MODES).toEqual(['composite', 'mip', 'minip', 'average']);
    expect(isSlabProjectionMode('composite')).toBe(false);
    expect(isSlabProjectionMode('minip')).toBe(true);
    expect(getMprProjectionLabel('minip')).toContain('MinIP');
    expect(clampSlabThicknessMm(0)).toBe(MIN_MPR_SLAB_THICKNESS_MM);
    expect(clampSlabThicknessMm(999)).toBe(MAX_MPR_SLAB_THICKNESS_MM);
    expect(clampSlabThicknessMm(12.6)).toBe(13);

    expect(
      extractMeasurementBadges(
        'Finding: 16.2 mm RUL nodule at z = -25.0 mm, -620 HU attenuation, Lung-RADS 4B',
      ),
    ).toEqual(['Lung-RADS 4B', '16.2 mm', '-620 HU']);

    const srSummary = collectStudySrSummary([
      {
        series_instance_uid: '1.2.3.4',
        series_description: 'Lung-RADS SR',
        sr_text: 'Finding: 16.2 mm nodule (z = -25.0 mm); Assessment: Lung-RADS 4B',
      },
    ]);
    expect(srSummary.totalReports).toBe(1);
    expect(srSummary.totalFindings).toBe(2);
    expect(srSummary.totalBadges).toBe(2);

    expect(buildWadoRsSeriesMetadataUrl('https://tomo.example.org/', '1.2', '1.2.3')).toBe(
      'https://tomo.example.org/dicomweb/studies/1.2/series/1.2.3/metadata',
    );
    expect(
      buildWadoUriInstanceUrl('http://127.0.0.1:8090/', '1.2', '1.2.3', '1.2.3.4', {
        frameNumber: 3,
      }),
    ).toBe(
      'http://127.0.0.1:8090/wado?requestType=WADO&studyUID=1.2&seriesUID=1.2.3&objectUID=1.2.3.4&frameNumber=3',
    );
  });

  it('lists, creates, tests, and deletes webhooks via Admin /api/webhooks endpoints', async () => {
    setAuthToken('admin-tok');
    const target = {
      id: 'wh-0001',
      url: 'https://ai.example.org/hook',
      has_secret: true,
      events: ['study.ingested', 'sr.created'],
      max_retries: 3,
      timeout_ms: 5000,
    };
    const delivery = {
      delivery_id: 'dlv-000002',
      target_id: 'wh-0001',
      url: 'https://ai.example.org/hook',
      event: 'webhook.test',
      status_code: 200,
      attempts: 1,
      ok: true,
      error: null,
      timestamp_unix_secs: 1700000000,
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            targets: [target],
            deliveries: [delivery],
            supported_events: ['study.ingested', 'sr.created'],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(target), {
          status: 201,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(delivery), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify(target), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const listed = await fetchWebhooks();
    expect(listed.targets).toHaveLength(1);
    expect(listed.deliveries[0].ok).toBe(true);
    expect(fetchMock.mock.calls[0][0]).toBe('/api/webhooks');

    const created = await createWebhookTarget({
      url: 'https://ai.example.org/hook',
      secret: 'secret',
      events: ['study.ingested', 'sr.created'],
    });
    expect(created.id).toBe('wh-0001');
    expect(created.has_secret).toBe(true);
    expect(fetchMock.mock.calls[1][1]?.method).toBe('POST');

    const tested = await testWebhookTarget('wh-0001');
    expect(tested.status_code).toBe(200);
    expect(fetchMock.mock.calls[2][0]).toBe('/api/webhooks/wh-0001/test');
    expect(fetchMock.mock.calls[2][1]?.method).toBe('POST');

    const deleted = await deleteWebhookTarget('wh-0001');
    expect(deleted.id).toBe('wh-0001');
    expect(fetchMock.mock.calls[3][0]).toBe('/api/webhooks/wh-0001');
    expect(fetchMock.mock.calls[3][1]?.method).toBe('DELETE');
  });

  it('matches Hanging Protocols and resolves 3D Volume Rendering presets', () => {
    expect(VOLUME_3D_PRESETS.length).toBeGreaterThanOrEqual(8);
    expect(getDefaultVolume3dPreset('CT', 'CHEST')).toBe('CT-Pulmonary-Arteries');
    expect(getDefaultVolume3dPreset('CT', 'BONE')).toBe('CT-Bone');
    expect(getDefaultVolume3dPreset('MR', 'BRAIN')).toBe('MR-T2-Brain');
    expect(getVolume3dPresetLabel('CT-Lung')).toBe('CT Lung Parenchyma');
    expect(getVolume3dPresetsForModality('CT').every((p) => p.modality === 'CT')).toBe(true);
    expect(getVolume3dPresetsForModality('MR').every((p) => p.modality === 'MR')).toBe(true);

    const chestCtSeries = {
      study_instance_uid: '1.2.3',
      series_instance_uid: '1.2.3.1',
      patient_id: 'PAT-1',
      patient_name: 'Rivera^Elena',
      accession_number: 'ACC-1',
      study_date: '20261115',
      study_description: 'CT Chest Pulmonary Nodule',
      modality: 'CT',
      body_part_examined: 'CHEST',
      series_number: 1,
      series_description: 'Axial Lung 2.5mm',
      instance_count: 64,
      frame_count: 64,
      rows: 192,
      columns: 192,
      spacing_x_mm: 1,
      spacing_y_mm: 1,
      spacing_z_mm: 2.5,
      window_center_default: -600,
      window_width_default: 1500,
      is_volumetric: true,
      sr_text: '',
      thumbnail_url: null,
      score: null,
    };

    const matchedCt = matchHangingProtocol(chestCtSeries);
    expect(matchedCt.id).toBe('ct-chest-oncology');
    expect(matchedCt.enableSegOverlay).toBe(true);
    expect(matchedCt.openReportsDrawer).toBe(true);
    expect(getApplicableProtocols(chestCtSeries).some((p) => p.viewMode === 'vr')).toBe(true);

    const flatMr = {
      ...chestCtSeries,
      modality: 'MR',
      body_part_examined: 'BRAIN',
      study_description: 'Brain MR Neuro',
      series_description: 'Ax T1',
      is_volumetric: false,
      frame_count: 1,
    };
    expect(matchHangingProtocol(flatMr).id).toBe('mr-brain-neuro');
    expect(getApplicableProtocols(flatMr).every((p) => !p.requiresVolumetric)).toBe(true);
    expect(BUILT_IN_HANGING_PROTOCOLS.some((p) => p.id === 'ct-chest-vr')).toBe(true);
  });

  it('steps Cine playback loops and clamps FPS safely', () => {
    expect(clampCineFps(Number.NaN)).toBe(8);
    expect(clampCineFps(0)).toBe(1);
    expect(clampCineFps(120)).toBe(30);
    expect(clampCineFps(11.6)).toBe(12);

    expect(nextCineSliceIndex(0, 1, 'boomerang', 1)).toEqual({ index: 0, direction: 1 });
    expect(nextCineSliceIndex(2, 3, 'loop', 1)).toEqual({ index: 0, direction: 1 });
    expect(nextCineSliceIndex(2, 3, 'boomerang', 1)).toEqual({ index: 1, direction: -1 });
    expect(nextCineSliceIndex(0, 3, 'boomerang', -1)).toEqual({ index: 1, direction: 1 });

    expect(
      resolveWorkstationShortcut('p', {}, {
        viewMode: 'stack',
        isVolumetric: true,
        hasSegmentations: false,
        hasOpenDrawer: false,
        presetCount: 3,
        canCine: true,
      }),
    ).toEqual({ type: 'toggleCine' });
    expect(
      resolveWorkstationShortcut('P', {}, {
        viewMode: 'stack',
        isVolumetric: false,
        hasSegmentations: false,
        hasOpenDrawer: false,
        presetCount: 3,
        canCine: false,
      }),
    ).toBeNull();
    expect(
      resolveWorkstationShortcut('i', {}, {
        viewMode: 'compare',
        isVolumetric: true,
        hasSegmentations: false,
        hasOpenDrawer: false,
        presetCount: 3,
      }),
    ).toEqual({ type: 'toggleHistogram' });
  });

  it('computes HU/intensity histograms, W/L band fractions, audit CSV, and De-ID preview', async () => {
    expect(computeIntensityHistogram([])).toBeNull();

    const constant = computeIntensityHistogram(new Int16Array([42, 42, 42]), {
      binCount: 16,
      modality: 'MR',
    });
    expect(constant).not.toBeNull();
    expect(constant!.unit).toBe('Intensity');
    expect(constant!.min).toBe(42);
    expect(constant!.max).toBe(42);
    expect(constant!.bins[0].normalizedHeight).toBe(1);

    const ctPixels = new Int16Array(200);
    for (let i = 0; i < ctPixels.length; i += 1) {
      ctPixels[i] = i;
    }
    const ctHist = computeIntensityHistogram(ctPixels, {
      binCount: 20,
      rescaleSlope: 2,
      rescaleIntercept: -1024,
      modality: 'CT',
      maxSamples: 50,
    });
    expect(ctHist).not.toBeNull();
    expect(ctHist!.unit).toBe('HU');
    expect(ctHist!.min).toBe(-1024);
    expect(ctHist!.sampleCount).toBeLessThanOrEqual(50);

    const band = windowRangeFraction(-1000, 1000, -200, 800);
    expect(band.leftPct).toBeCloseTo(20, 4);
    expect(band.widthPct).toBeCloseTo(40, 4);

    const csv = buildAuditLogCsv([
      {
        seq: 7,
        timestamp_unix_ms: 1_700_000_000_000,
        event: 'deid.preview',
        outcome: 'ok',
        actor_role: 'admin',
        actor_fingerprint: 'tok:abcd',
        details: { profile: 'basic', note: 'hello, "world"' },
        prev_hash: '0',
        entry_hash: 'a',
      },
    ]);
    expect(csv.startsWith('seq,timestamp_utc,event,outcome,actor_role,actor_fingerprint,details,entry_hash\n')).toBe(
      true,
    );
    expect(csv).toContain('7,2023-11-14T22:13:20.000Z,deid.preview,ok,admin,tok:abcd');
    expect(csv).toContain('""profile""');
    expect(csv).toContain('""world\\""');

    const previewReport = {
      profile: 'basic',
      date_strategy: 'generalize_year',
      deidentification_method: 'DICOM PS3.15 Basic Profile',
      total_input_tags: 4,
      removed_count: 1,
      modified_count: 1,
      retained_count: 2,
      entries: [
        { tag: '00100010', action: 'removed', before: 'Doe^Jane', after: null },
      ],
    };
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response(JSON.stringify(previewReport), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
    );
    vi.stubGlobal('fetch', fetchMock);
    const res = await previewDeidPolicy({ profile: 'basic', dicom_json: {} });
    expect(res.removed_count).toBe(1);
    expect(fetchMock).toHaveBeenCalledWith('/api/deid/preview', expect.anything());
  });

  it('lists AI inference models and executes series inference via REST API', async () => {
    const fetchMock = vi
      .fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response(
          JSON.stringify({
            models: [
              {
                id: 'ct-nodule-detector-v1',
                name: 'CT Nodule Detector',
                kind: 'builtin_cpu',
                modalities: ['CT'],
                description: '3D nodule detector',
                outputs: ['DICOM SEG', 'TID 1500 SR'],
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            models: [
              {
                id: 'ct-nodule-detector-v1',
                name: 'CT Nodule Detector',
                kind: 'builtin_cpu',
                modalities: ['CT'],
                description: '3D nodule detector',
                outputs: ['DICOM SEG', 'TID 1500 SR'],
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            model_id: 'ct-nodule-detector-v1',
            study_instance_uid: '1.2.3',
            series_instance_uid: '1.2.3.1',
            findings: [
              {
                label: 'AI Candidate Lesion',
                voxel_count: 48,
                volume_mm3: 96.0,
                max_diameter_mm: 6.0,
                mean_value: 50.0,
                std_dev: 0.0,
                centroid_z_mm: -22.5,
                slice_index: 2,
              },
            ],
            summary_text: 'Detected 1 lesion',
            execution_ms: 14,
            seg_series_instance_uid: '1.2.3.99',
            sr_series_instance_uid: '1.2.3.100',
            workitem_uid: '1.2.3.500',
            workitem_state: 'COMPLETED',
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      );
    vi.stubGlobal('fetch', fetchMock);

    const models = await fetchInferenceModels();
    expect(models).toHaveLength(1);
    expect(models[0].id).toBe('ct-nodule-detector-v1');

    const run = await runSeriesInference('1.2.3', '1.2.3.1', {
      model_id: 'ct-nodule-detector-v1',
      workitem_uid: '1.2.3.500',
    });
    expect(run.seg_series_instance_uid).toBe('1.2.3.99');
    expect(run.sr_series_instance_uid).toBe('1.2.3.100');
    expect(run.workitem_state).toBe('COMPLETED');
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/studies/1.2.3/series/1.2.3.1/inference',
      expect.objectContaining({ method: 'POST' }),
    );
  });

  it('lists and creates DICOM GSPS presentation states and syncs FHIR R4 Tasks', async () => {
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            presentation_states: [
              {
                pr_series_instance_uid: '1.2.3.900',
                pr_sop_instance_uid: '1.2.3.900.1',
                referenced_study_uid: '1.2.3',
                referenced_series_uid: '1.2.3.1',
                referenced_sop_instance_uids: ['1.2.3.1.1'],
                label: 'LUNG_VIEW',
                description: 'GSPS: LUNG_VIEW',
                creator_name: 'Tomo^Viewer',
                creation_date: '20261212',
                window_center: -600,
                window_width: 1500,
                invert: true,
                rotation_deg: 90,
                horizontal_flip: false,
                text_annotations: [{ text: 'Check apex', anchor_x: 0.5, anchor_y: 0.2 }],
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            pr_series_instance_uid: '1.2.3.901',
            pr_sop_instance_uid: '1.2.3.901.1',
            ingested_instances: 1,
            summary: {
              pr_series_instance_uid: '1.2.3.901',
              pr_sop_instance_uid: '1.2.3.901.1',
              referenced_study_uid: '1.2.3',
              referenced_series_uid: '1.2.3.1',
              referenced_sop_instance_uids: ['1.2.3.1.1'],
              label: 'INVERSE_ROT',
              description: 'Inverse 180',
              creator_name: 'Tomo^Viewer',
              creation_date: '20261212',
              window_center: 40,
              window_width: 400,
              invert: true,
              rotation_deg: 180,
              horizontal_flip: true,
              text_annotations: [],
            },
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            resourceType: 'Task',
            id: '2.25.555',
            status: 'requested',
            priority: 'stat',
            focus: { reference: 'ImagingStudy/1.2.3' },
          }),
          { status: 201, headers: { 'Content-Type': 'application/fhir+json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            resourceType: 'Bundle',
            type: 'searchset',
            total: 1,
            entry: [
              {
                resource: {
                  resourceType: 'Task',
                  id: '2.25.555',
                  status: 'requested',
                },
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/fhir+json' } },
        ),
      );
    vi.stubGlobal('fetch', fetchMock);

    const states = await fetchSeriesPresentationStates('1.2.3', '1.2.3.1');
    expect(states).toHaveLength(1);
    expect(states[0].label).toBe('LUNG_VIEW');

    const created = await createSeriesPresentationState('1.2.3', '1.2.3.1', {
      label: 'INVERSE_ROT',
      invert: true,
      rotation_deg: 180,
      horizontal_flip: true,
    });
    expect(created.summary.rotation_deg).toBe(180);

    const task = await createFhirTask({
      status: 'requested',
      priority: 'stat',
      focus: { reference: 'ImagingStudy/1.2.3' },
    });
    expect(task.id).toBe('2.25.555');

    const listed = await fetchFhirTasks({ status: 'requested' });
    expect(listed).toHaveLength(1);
    expect(listed[0].id).toBe('2.25.555');
  });

  it('lists and creates DICOM RTSTRUCTs and projects 3D patient points to pixels', async () => {
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            study_instance_uid: '1.2.3',
            referenced_series_instance_uid: '1.2.3.1',
            rtstructs: [
              {
                rt_series_instance_uid: '2.25.10',
                rt_sop_instance_uid: '2.25.11',
                referenced_study_uid: '1.2.3',
                referenced_series_uids: ['1.2.3.1'],
                structure_set_label: 'CHEST_PLAN',
                structure_set_name: 'Thoracic',
                structure_set_date: '20261231',
                rois: [
                  {
                    roi_number: 1,
                    roi_name: 'PTV_LUNG',
                    roi_description: 'Target',
                    roi_interpreted_type: 'PTV',
                    display_color_rgb: [255, 64, 64],
                    contour_count: 1,
                    point_count: 3,
                    contours: [
                      {
                        geometric_type: 'CLOSED_PLANAR',
                        z_mm: 0,
                        points: [
                          [0, 0, 0],
                          [10, 0, 0],
                          [5, 10, 0],
                        ],
                      },
                    ],
                  },
                ],
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            rt_series_instance_uid: '2.25.20',
            rt_sop_instance_uid: '2.25.21',
            ingested_instances: 1,
            summary: {
              rt_series_instance_uid: '2.25.20',
              rt_sop_instance_uid: '2.25.21',
              referenced_study_uid: '1.2.3',
              referenced_series_uids: ['1.2.3.1'],
              structure_set_label: 'NEW_PLAN',
              structure_set_name: 'NEW_PLAN',
              structure_set_date: '20261231',
              rois: [],
            },
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        ),
      );
    vi.stubGlobal('fetch', fetchMock);

    const list = await fetchSeriesRtStructs('1.2.3', '1.2.3.1');
    expect(list).toHaveLength(1);
    expect(list[0].rois[0].roi_name).toBe('PTV_LUNG');

    const created = await createSeriesRtStruct('1.2.3', '1.2.3.1', {
      label: 'NEW_PLAN',
      rois: [
        {
          roi_name: 'SPINAL_CORD',
          contours: [{ geometric_type: 'POINT', points: [[1, 2, 3]] }],
        },
      ],
    });
    expect(created.summary.structure_set_label).toBe('NEW_PLAN');

    const px = projectRtPointToPixel([-90, -80, 10], [-100, -100, 10], [1, 0, 0, 0, 1, 0], 2, 0.5);
    expect(px).toEqual([20, 10]);
    expect(projectRtPointToPixel([0, 0, 0], [0, 0, 0], [1, 0, 0, 0, 1, 0], 0, 1)).toBeNull();
  });

  it('lists, uploads, and fetches DICOM Encapsulated PDF documents', async () => {
    const samplePdf = new Uint8Array([0x25, 0x50, 0x44, 0x46, 0x2d, 0x31, 0x2e, 0x34]);
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            study_instance_uid: '1.2.3',
            documents: [
              {
                study_instance_uid: '1.2.3',
                series_instance_uid: '2.25.30',
                sop_instance_uid: '2.25.31',
                document_title: 'Oncology Summary',
                mime_type: 'application/pdf',
                byte_length: 8,
                content_date: '20261231',
                series_description: 'PDF: Oncology Summary',
                referenced_series_uids: ['1.2.3.1'],
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            series_instance_uid: '2.25.40',
            sop_instance_uid: '2.25.41',
            ingested_instances: 1,
            summary: {
              study_instance_uid: '1.2.3',
              series_instance_uid: '2.25.40',
              sop_instance_uid: '2.25.41',
              document_title: 'Uploaded Report',
              mime_type: 'application/pdf',
              byte_length: 8,
              content_date: '20261231',
              series_description: 'PDF: Uploaded Report',
              referenced_series_uids: ['1.2.3.1'],
            },
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(samplePdf, {
          status: 200,
          headers: { 'Content-Type': 'application/pdf' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const docs = await fetchStudyDocuments('1.2.3');
    expect(docs).toHaveLength(1);
    expect(docs[0].document_title).toBe('Oncology Summary');

    const uploaded = await uploadSeriesEncapsulatedPdf('1.2.3', '1.2.3.1', samplePdf, {
      title: 'Uploaded Report',
    });
    expect(uploaded.summary.document_title).toBe('Uploaded Report');

    const blob = await fetchEncapsulatedPdfBlob('1.2.3', '2.25.40', '2.25.41');
    expect(blob.size).toBe(8);
  });

  it('fetches WSI pyramid metadata and tiles (including 204 sparse tiles)', async () => {
    expect(buildWsiTileUrl('1.2', '1.2.3', 0, 1, 2, 'png')).toBe(
      '/api/studies/1.2/series/1.2.3/wsi/tiles/0/1/2?format=png',
    );
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            study_instance_uid: '1.2',
            series_instance_uid: '1.2.3',
            base_width: 128,
            base_height: 128,
            levels: [
              {
                level_index: 0,
                sop_instance_uid: '1.2.3.1',
                image_type: 'VOLUME',
                total_width: 128,
                total_height: 128,
                tile_width: 64,
                tile_height: 64,
                tiles_x: 2,
                tiles_y: 2,
                frame_count: 4,
                downsample: 1,
                dimension_organization_type: 'TILED_FULL',
              },
            ],
            ancillary_images: [],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(new Uint8Array([0xff, 0xd8, 0xff]), {
          status: 200,
          headers: { 'Content-Type': 'image/jpeg' },
        }),
      )
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    vi.stubGlobal('fetch', fetchMock);

    const pyr = await fetchWsiPyramid('1.2', '1.2.3');
    expect(pyr.levels).toHaveLength(1);
    expect(pyr.base_width).toBe(128);

    const tile = await fetchWsiTileBlob('1.2', '1.2.3', 0, 0, 0, 'jpeg');
    expect(tile?.size).toBe(3);

    const sparseMissing = await fetchWsiTileBlob('1.2', '1.2.3', 0, 1, 1, 'jpeg');
    expect(sparseMissing).toBeNull();
  });

  it('builds Arrow IPC cohort URLs, manages saved SQL queries, and computes cohort analytics', async () => {
    const arrowUrl = buildCohortExportUrl({ scope: 'series', format: 'arrow', modality: 'CT' });
    expect(arrowUrl).toBe('/api/export/series?format=arrow&modality=CT');

    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            id: 'sql_1_1',
            name: 'Modality Summary',
            description: '',
            sql: 'SELECT modality, COUNT(*) FROM dicom_series GROUP BY modality',
            created_at_unix_secs: 100,
            updated_at_unix_secs: 100,
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            queries: [
              {
                id: 'sql_1_1',
                name: 'Modality Summary',
                description: '',
                sql: 'SELECT modality, COUNT(*) FROM dicom_series GROUP BY modality',
                created_at_unix_secs: 100,
                updated_at_unix_secs: 100,
              },
            ],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ deleted: { id: 'sql_1_1' } }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const saved = await saveSqlQuery({
      name: 'Modality Summary',
      sql: 'SELECT modality, COUNT(*) FROM dicom_series GROUP BY modality',
    });
    expect(saved.id).toBe('sql_1_1');

    const listed = await fetchSavedSqlQueries();
    expect(listed).toHaveLength(1);
    expect(listed[0].name).toBe('Modality Summary');

    await deleteSavedSqlQuery('sql_1_1');
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/sql/saved/sql_1_1',
      expect.objectContaining({ method: 'DELETE' }),
    );

    const analytics = computeCohortAnalytics([
      {
        study_instance_uid: '1.2.3',
        patient_id: 'PAT-1',
        patient_name: 'Doe^Jane',
        accession_number: 'ACC-1',
        study_date: '20261201',
        study_description: 'CT Chest',
        modalities: ['CT', 'SEG'],
        max_score: null,
        series: [
          {
            study_instance_uid: '1.2.3',
            series_instance_uid: '1.2.3.1',
            patient_id: 'PAT-1',
            patient_name: 'Doe^Jane',
            accession_number: 'ACC-1',
            study_date: '20261201',
            study_description: 'CT Chest',
            modality: 'CT',
            body_part_examined: 'CHEST',
            series_number: 1,
            series_description: 'Axial Lung',
            instance_count: 64,
            frame_count: 64,
            rows: 192,
            columns: 192,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 2.5,
            window_center_default: -600,
            window_width_default: 1500,
            is_volumetric: true,
            sr_text: '',
            cohort_tags: ['baseline'],
            thumbnail_url: null,
            score: null,
          },
          {
            study_instance_uid: '1.2.3',
            series_instance_uid: '1.2.3.2',
            patient_id: 'PAT-1',
            patient_name: 'Doe^Jane',
            accession_number: 'ACC-1',
            study_date: '20261201',
            study_description: 'CT Chest',
            modality: 'SEG',
            body_part_examined: 'CHEST',
            series_number: 2,
            series_description: 'Nodule SEG',
            instance_count: 1,
            frame_count: 4,
            rows: 192,
            columns: 192,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 2.5,
            window_center_default: 128,
            window_width_default: 255,
            is_volumetric: false,
            sr_text: '',
            cohort_tags: [],
            thumbnail_url: null,
            score: null,
          },
        ],
      },
    ]);
    expect(analytics.totalStudies).toBe(1);
    expect(analytics.totalSeries).toBe(2);
    expect(analytics.totalFrames).toBe(68);
    expect(analytics.volumetricSeries).toBe(1);
    expect(analytics.modalities[0].label).toBe('CT');
    expect(analytics.bodyParts[0].label).toBe('CHEST');
    expect(analytics.years[0].label).toBe('2026');
  });

  it('supports pluggable fetchImpl, baseUrl, dynamic headers, and Cornerstone origins', async () => {
    const calls: Array<{ url: string; headers: Headers }> = [];
    const customFetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({ url: String(input), headers: new Headers(init?.headers) });
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    });

    setAuthToken('mem-token-1');
    configureApiClient({
      fetchImpl: customFetch,
      baseUrl: '/proxy/imaging/',
      getHeaders: async () => ({ 'X-Tenant-Slug': 'clinic-a' }),
      withCredentials: true,
    });

    expect(getApiBaseUrl()).toBe('/proxy/imaging');
    expect(getCornerstoneWithCredentials()).toBe(true);
    expect(resolveApiUrl('/api/stats')).toBe('/proxy/imaging/api/stats');
    expect(resolveApiUrl('https://cdn.example.org/item')).toBe('https://cdn.example.org/item');
    expect(resolveApiOrigin('https://app.example.org')).toBe('https://app.example.org/proxy/imaging');

    const res = await apiFetch('/api/stats');
    expect(res.ok).toBe(true);
    expect(calls.length).toBe(1);
    expect(calls[0].url).toBe('/proxy/imaging/api/stats');
    expect(calls[0].headers.get('Authorization')).toBe('Bearer mem-token-1');
    expect(calls[0].headers.get('X-Tenant-Slug')).toBe('clinic-a');

    const csHeaders = await getCornerstoneBeforeSendHeaders();
    expect(csHeaders).toEqual({
      'X-Tenant-Slug': 'clinic-a',
      Authorization: 'Bearer mem-token-1',
    });

    // Preserves 401 and 403 error mapping over custom fetchImpl
    configureApiClient({
      fetchImpl: async () => new Response('unauthorized', { status: 401 }),
    });
    await expect(apiFetch('/api/stats')).rejects.toBeInstanceOf(ApiUnauthorizedError);

    configureApiClient({
      fetchImpl: async () => new Response(JSON.stringify({ error: 'tenant denied' }), { status: 403 }),
    });
    await expect(apiFetch('/api/stats')).rejects.toThrow('tenant denied');

    // Absolute baseUrl maps Cornerstone WADO-RS origin directly
    configureApiClient({ baseUrl: 'https://gateway.example.org/v1/' });
    expect(resolveApiOrigin('https://app.example.org')).toBe('https://gateway.example.org/v1');

    resetApiClientConfig();
    expect(getApiBaseUrl()).toBe('');
    expect(getCornerstoneWithCredentials()).toBe(false);
    expect(resolveApiOrigin('https://app.example.org/')).toBe('https://app.example.org');
  });

  it('prefetchStudyPriors posts policy payload, encodes study UID, and surfaces 401/403 errors', async () => {
    const calls: Array<{ url: string; method?: string; body?: string }> = [];
    configureApiClient({
      fetchImpl: async (input, init) => {
        calls.push({
          url: String(input),
          method: init?.method,
          body: typeof init?.body === 'string' ? init.body : undefined,
        });
        return new Response(
          JSON.stringify({
            current_study_uid: '1.2.3/4',
            source_ae: 'PACS_ARCHIVE',
            move_destination_ae: 'TOMO',
            dry_run: true,
            candidates_found: 2,
            selected_prior_uids: ['1.2.3.0'],
            already_local_uids: [],
            moved_priors: [],
            total_completed_subops: 0,
            total_failed_subops: 0,
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      },
    });

    const rep = await prefetchStudyPriors('1.2.3/4', {
      source_ae: 'PACS_ARCHIVE',
      max_priors: 2,
      lookback_days: 180,
      match_modality: true,
      match_body_part: false,
      dry_run: true,
    });
    expect(rep.selected_prior_uids).toEqual(['1.2.3.0']);
    expect(calls[0].url).toBe('/api/studies/1.2.3%2F4/prefetch');
    expect(calls[0].method).toBe('POST');
    expect(JSON.parse(calls[0].body ?? '{}')).toEqual({
      source_ae: 'PACS_ARCHIVE',
      max_priors: 2,
      lookback_days: 180,
      match_modality: true,
      match_body_part: false,
      dry_run: true,
    });

    configureApiClient({
      fetchImpl: async () => new Response('unauthorized', { status: 401 }),
    });
    await expect(prefetchStudyPriors('1.2.3')).rejects.toBeInstanceOf(ApiUnauthorizedError);

    configureApiClient({
      fetchImpl: async () => new Response('forbidden', { status: 403 }),
    });
    await expect(prefetchStudyPriors('1.2.3')).rejects.toBeInstanceOf(ApiForbiddenError);
  });

  it('createSecondaryCapture posts SC payload, encodes UIDs, and surfaces 401/403 errors', async () => {
    const calls: Array<{ url: string; method?: string; body?: string }> = [];
    configureApiClient({
      fetchImpl: async (input, init) => {
        calls.push({
          url: String(input),
          method: init?.method,
          body: typeof init?.body === 'string' ? init.body : undefined,
        });
        return new Response(
          JSON.stringify({
            study_instance_uid: '1.2.3',
            referenced_series_uid: '1.2.3.4',
            sc_series_instance_uid: '2.25.100',
            sc_sop_instance_uid: '2.25.200',
            rows: 512,
            columns: 512,
            ingested_instances: 1,
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        );
      },
    });

    const sc = await createSecondaryCapture('1.2.3/a', '1.2.3/b', {
      frame_index: 2,
      series_description: 'Chest Key Snapshot',
      window: '-600,1500',
      banner_text: 'RUL NODULE',
      boxes: [{ x: 10, y: 20, width: 32, height: 32, label: 'ROI' }],
      deidentify: true,
    });
    expect(sc.sc_series_instance_uid).toBe('2.25.100');
    expect(calls[0].url).toBe('/api/studies/1.2.3%2Fa/series/1.2.3%2Fb/secondary-capture');
    expect(calls[0].method).toBe('POST');
    expect(JSON.parse(calls[0].body ?? '{}')).toEqual({
      frame_index: 2,
      series_description: 'Chest Key Snapshot',
      window: '-600,1500',
      banner_text: 'RUL NODULE',
      boxes: [{ x: 10, y: 20, width: 32, height: 32, label: 'ROI' }],
      deidentify: true,
    });

    configureApiClient({
      fetchImpl: async () => new Response('unauthorized', { status: 401 }),
    });
    await expect(createSecondaryCapture('1.2.3', '1.2.3.4')).rejects.toBeInstanceOf(
      ApiUnauthorizedError,
    );

    configureApiClient({
      fetchImpl: async () => new Response('forbidden', { status: 403 }),
    });
    await expect(createSecondaryCapture('1.2.3', '1.2.3.4')).rejects.toBeInstanceOf(
      ApiForbiddenError,
    );
  });

  it('fetches live gateway status and maps 401/403 auth errors', async () => {
    const calls: string[] = [];
    configureApiClient({
      fetchImpl: async (input) => {
        calls.push(String(input));
        return new Response(
          JSON.stringify({
            dimse_enabled: true,
            dimse_ae_title: 'TOMO_GW',
            dimse_port: 11112,
            dimse_strict_ae: true,
            dimse_tls_enabled: true,
            dimse_mtls_enabled: true,
            dimse_outbound_tls_enabled: false,
            dimse_allowed_calling_aes: ['CT_01'],
            ingest_mode: 'both',
            prefetch_enabled: true,
            prefetch_source_ae: 'PACS_TLS',
            prefetch_move_destination_ae: null,
            prefetch_max_priors: 3,
            prefetch_lookback_days: 365,
            prefetch_match_modality: true,
            prefetch_match_body_part: true,
            peers: [
              {
                ae_title: 'PACS_TLS',
                protocol: 'dimse_tls',
                endpoint: 'tls://10.0.0.10:2762',
                tls_enabled: true,
                supports_prefetch: true,
              },
            ],
            spool: {
              enabled: true,
              ingest_mode: 'both',
              spool_dir: '/data/spool',
              grace_ms: 500,
              idle_debounce_ms: 5000,
              max_study_wait_ms: 60000,
              inflight_bytes: 0,
              max_inflight_bytes: 536870912,
              inflight_utilization_pct: 0,
              inflight_studies_count: 0,
              inflight_studies: [],
              assembled_history_entries: 1,
              max_history_entries: 10000,
              recent_assemblies: [],
            },
            telemetry: {
              dimse_associations_active: 0,
              dimse_associations_accepted: 2,
              dimse_associations_rejected: 0,
              study_routes_total: 1,
              stow_pushes_total: 0,
              prefetch_runs_total: 1,
              prefetch_priors_moved_total: 2,
            },
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      },
    });

    const status = await fetchGatewayStatus();
    expect(calls[0]).toBe('/api/gateway/status');
    expect(status.dimse_mtls_enabled).toBe(true);
    expect(status.peers[0].protocol).toBe('dimse_tls');
    expect(status.telemetry.prefetch_priors_moved_total).toBe(2);

    configureApiClient({
      fetchImpl: async () => new Response('unauthorized', { status: 401 }),
    });
    await expect(fetchGatewayStatus()).rejects.toBeInstanceOf(ApiUnauthorizedError);

    configureApiClient({
      fetchImpl: async () => new Response('forbidden', { status: 403 }),
    });
    await expect(fetchGatewayStatus()).rejects.toBeInstanceOf(ApiForbiddenError);
  });

  it('POSTs /api/gateway/peers/{ae}/test and /api/gateway/spool/flush with RBAC error handling', async () => {
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    configureApiClient({
      fetchImpl: async (input, init) => {
        const url = String(input);
        calls.push({
          url,
          method: init?.method ?? 'GET',
          body: typeof init?.body === 'string' ? init.body : undefined,
        });
        if (url.endsWith('/test')) {
          return new Response(
            JSON.stringify({
              ae_title: 'PACS_ARCHIVE',
              protocol: 'dimse_tls',
              endpoint: 'tls://10.0.0.10:2762',
              tls_enabled: true,
              ok: true,
              latency_ms: 12,
              dimse_status: 0,
              detail: 'C-ECHO success (0x0000)',
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        return new Response(
          JSON.stringify({
            flushed_studies: 1,
            total_sops: 8,
            assembled: [],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      },
    });

    const probe = await testGatewayPeer('PACS_ARCHIVE');
    expect(calls[0]).toEqual({
      url: '/api/gateway/peers/PACS_ARCHIVE/test',
      method: 'POST',
      body: undefined,
    });
    expect(probe.ok).toBe(true);
    expect(probe.latency_ms).toBe(12);

    const flushAll = await flushGatewaySpool();
    expect(calls[1]).toEqual({
      url: '/api/gateway/spool/flush',
      method: 'POST',
      body: '{}',
    });
    expect(flushAll.flushed_studies).toBe(1);

    const hash = 'a'.repeat(64);
    await flushGatewaySpool(hash);
    expect(calls[2]).toEqual({
      url: '/api/gateway/spool/flush',
      method: 'POST',
      body: JSON.stringify({ study_uid_hash: hash }),
    });

    configureApiClient({
      fetchImpl: async () => new Response('forbidden', { status: 403 }),
    });
    await expect(testGatewayPeer('PACS_ARCHIVE')).rejects.toBeInstanceOf(ApiForbiddenError);
    await expect(flushGatewaySpool()).rejects.toBeInstanceOf(ApiForbiddenError);
  });

  it('POSTs /api/gateway/peers and DELETEs /api/gateway/peers/{ae} with error handling', async () => {
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    configureApiClient({
      fetchImpl: async (input, init) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        calls.push({
          url,
          method,
          body: typeof init?.body === 'string' ? init.body : undefined,
        });
        if (method === 'POST') {
          return new Response(
            JSON.stringify({
              ae_title: 'AI_ROUTER',
              protocol: 'stow_rs_tls',
              endpoint: 'https://ai.example.org/dicomweb/studies',
              tls_enabled: true,
              supports_prefetch: false,
              source: 'runtime',
              removable: true,
            }),
            { status: 201, headers: { 'Content-Type': 'application/json' } },
          );
        }
        return new Response(JSON.stringify({ deleted: true, ae_title: 'AI_ROUTER' }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      },
    });

    const created = await registerGatewayPeer(
      'AI_ROUTER',
      'stows://ai.example.org/dicomweb/studies',
    );
    expect(calls[0]).toEqual({
      url: '/api/gateway/peers',
      method: 'POST',
      body: JSON.stringify({
        ae_title: 'AI_ROUTER',
        endpoint: 'stows://ai.example.org/dicomweb/studies',
      }),
    });
    expect(created.removable).toBe(true);

    const removed = await deleteGatewayPeer('AI_ROUTER');
    expect(calls[1]).toEqual({
      url: '/api/gateway/peers/AI_ROUTER',
      method: 'DELETE',
      body: undefined,
    });
    expect(removed.deleted).toBe(true);

    configureApiClient({
      fetchImpl: async () => new Response('forbidden', { status: 403 }),
    });
    await expect(registerGatewayPeer('X', '10.0.0.1:104')).rejects.toBeInstanceOf(
      ApiForbiddenError,
    );
    await expect(deleteGatewayPeer('X')).rejects.toBeInstanceOf(ApiForbiddenError);
  });

  it('supports calling-AE allowlist, peer egress policy, outbound queue, and MWL query APIs', async () => {
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    configureApiClient({
      fetchImpl: async (input, init) => {
        const url = String(input);
        const method = init?.method ?? 'GET';
        calls.push({
          url,
          method,
          body: typeof init?.body === 'string' ? init.body : undefined,
        });
        if (url === '/api/gateway/calling-aes' && method === 'PUT') {
          return new Response(
            JSON.stringify({
              static_calling_aes: [],
              runtime_calling_aes: ['CT_01', 'MR_02'],
              allowed_calling_aes: ['CT_01', 'MR_02'],
              enforced: true,
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url === '/api/gateway/peers/PACS/policy') {
          if (method === 'DELETE') {
            return new Response(JSON.stringify({ deleted: true, ae_title: 'PACS' }), {
              status: 200,
              headers: { 'Content-Type': 'application/json' },
            });
          }
          return new Response(
            JSON.stringify({
              ae_title: 'PACS',
              configured: true,
              policy: {
                target_transfer_syntax: '1.2.840.10008.1.2.5',
                tag_overrides: { '00080080': 'HOSP' },
                strip_tags: ['00081010'],
                strip_private_tags: true,
              },
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url === '/api/gateway/outbound/status') {
          return new Response(
            JSON.stringify({
              enabled: true,
              queue_dir: '/data/outbound',
              pending: 1,
              retrying: 0,
              delivered: 2,
              dead_letter: 1,
              recent_jobs: [
                {
                  job_id: 'job-1',
                  study_uid_sha256: 'abc123',
                  destination_ae: 'PACS',
                  destination_endpoint: '10.0.0.5:104',
                  transport: 'dimse_c_store',
                  state: 'dead_letter',
                  attempts: 5,
                  max_attempts: 5,
                  instance_count: 10,
                  payload_bytes: 1024,
                  next_attempt_at_ms: 0,
                  created_at_ms: 1,
                  updated_at_ms: 2,
                },
              ],
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url === '/api/gateway/outbound/job-1/retry' && method === 'POST') {
          return new Response(
            JSON.stringify({
              job_id: 'job-1',
              study_uid_sha256: 'abc123',
              destination_ae: 'PACS',
              destination_endpoint: '10.0.0.5:104',
              transport: 'dimse_c_store',
              state: 'pending',
              attempts: 0,
              max_attempts: 5,
              instance_count: 10,
              payload_bytes: 1024,
              next_attempt_at_ms: 0,
              created_at_ms: 1,
              updated_at_ms: 3,
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        if (url === '/api/gateway/mwl/query' && method === 'POST') {
          return new Response(
            JSON.stringify({
              source_ae: 'RIS_MWL',
              count: 1,
              items: [{ patient_id: 'PAT-1', modality: 'CT', accession_number: 'ACC-9' }],
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
          );
        }
        return new Response('not found', { status: 404 });
      },
    });

    const aes = await replaceGatewayCallingAes(['CT_01', 'MR_02']);
    expect(aes.enforced).toBe(true);
    expect(aes.allowed_calling_aes).toEqual(['CT_01', 'MR_02']);

    const saved = await upsertGatewayPeerPolicy('PACS', {
      target_transfer_syntax: '1.2.840.10008.1.2.5',
      tag_overrides: { '00080080': 'HOSP' },
      strip_tags: ['00081010'],
      strip_private_tags: true,
    });
    expect(saved.configured).toBe(true);
    const loaded = await fetchGatewayPeerPolicy('PACS');
    expect(loaded.policy.strip_private_tags).toBe(true);
    const deleted = await deleteGatewayPeerPolicy('PACS');
    expect(deleted.deleted).toBe(true);

    const out = await fetchOutboundQueueStatus();
    expect(out.dead_letter).toBe(1);
    const retried = await retryOutboundJob('job-1');
    expect(retried.state).toBe('pending');

    const mwl = await queryGatewayMwl({ source_ae: 'RIS_MWL', modality: 'CT' });
    expect(mwl.count).toBe(1);
    expect(mwl.items[0].accession_number).toBe('ACC-9');
  });

  it('lists, creates, and downloads DICOM Key Object Selections (KOS)', async () => {
    configureApiClient({ baseUrl: 'http://localhost:8090' });
    const mockSummary = {
      study_instance_uid: '1.2.3',
      kos_series_instance_uid: '2.25.100',
      kos_sop_instance_uid: '2.25.101',
      series_description: 'KOS: For Teaching',
      content_date: '20270101',
      content_time: '120000',
      title: {
        code_value: '113004',
        coding_scheme_designator: 'DCM',
        code_meaning: 'For Teaching',
      },
      description: 'Key nodule slice',
      retrieve_ae_title: 'TOMO_PACS',
      referenced_series_uids: ['1.2.3.1'],
      referenced_objects: [
        {
          study_instance_uid: '1.2.3',
          series_instance_uid: '1.2.3.1',
          sop_instance_uid: '1.2.3.1.1',
          sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
          frame_numbers: [1],
        },
      ],
    };
    const fetchMock = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({ study_instance_uid: '1.2.3', key_objects: [mockSummary] }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            kos_series_instance_uid: '2.25.100',
            kos_sop_instance_uid: '2.25.101',
            summary: mockSummary,
            ingested_instances: 1,
          }),
          { status: 201, headers: { 'Content-Type': 'application/json' } },
        ),
      )
      .mockResolvedValueOnce(
        new Response(new Uint8Array([0x44, 0x49, 0x43, 0x4d]), {
          status: 200,
          headers: { 'Content-Type': 'application/dicom' },
        }),
      );
    vi.stubGlobal('fetch', fetchMock);

    const listed = await fetchStudyKeyObjects('1.2.3');
    expect(listed).toHaveLength(1);
    expect(listed[0].title.code_value).toBe('113004');
    expect(listed[0].retrieve_ae_title).toBe('TOMO_PACS');

    const created = await createStudyKeyObject('1.2.3', {
      title_code: '113004',
      description: 'Key nodule slice',
      retrieve_ae_title: 'TOMO_PACS',
      references: [
        {
          series_instance_uid: '1.2.3.1',
          sop_instance_uid: '1.2.3.1.1',
          frame_numbers: [1],
        },
      ],
    });
    expect(created.kos_sop_instance_uid).toBe('2.25.101');
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      'http://localhost:8090/api/studies/1.2.3/key-objects',
      expect.objectContaining({ method: 'POST' }),
    );

    const blob = await fetchKeyObjectDicomBlob('1.2.3', '2.25.100', '2.25.101');
    expect(blob.size).toBe(4);
    expect(fetchMock).toHaveBeenNthCalledWith(
      3,
      'http://localhost:8090/api/studies/1.2.3/key-objects/2.25.100/2.25.101/dicom',
      expect.anything(),
    );
  });

  afterEach(() => {
    setAuthToken(null);
    resetApiClientConfig();
    vi.unstubAllGlobals();
  });
});
