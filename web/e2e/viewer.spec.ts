import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';

const STUDY_UID = '1.2.826.0.1.3680043.10.5432.1001';
const CT_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.1';
const SR_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.2';
const SEG_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.3';
const SOP_UID = `${CT_SERIES_UID}.1`;
const SEG_SOP_UID = `${SEG_SERIES_UID}.1`;

// 1x1 transparent PNG
const TINY_PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=',
  'base64',
);

function buildSyntheticSegMaskMultipart(rows = 64, cols = 64): Buffer {
  const maskBytes = Buffer.alloc(rows * cols);
  for (let y = 0; y < rows; y++) {
    for (let x = 0; x < cols; x++) {
      const dx = x - cols / 2;
      const dy = y - rows / 2;
      maskBytes[y * cols + x] = dx * dx + dy * dy < 144 ? 255 : 0;
    }
  }
  const boundary = 'tomo-boundary';
  const head = Buffer.from(
    `--${boundary}\r\nContent-Type: application/octet-stream; transfer-syntax=1.2.840.10008.1.2.1\r\nContent-Length: ${maskBytes.length}\r\n\r\n`,
  );
  const tail = Buffer.from(`\r\n--${boundary}--\r\n`);
  return Buffer.concat([head, maskBytes, tail]);
}

function buildSyntheticFrameMultipart(rows = 64, cols = 64): Buffer {
  const pixelBytes = Buffer.alloc(rows * cols * 2);
  for (let y = 0; y < rows; y++) {
    for (let x = 0; x < cols; x++) {
      const dx = x - cols / 2;
      const dy = y - rows / 2;
      const val = dx * dx + dy * dy < 225 ? 1100 : 250;
      pixelBytes.writeUInt16LE(val, (y * cols + x) * 2);
    }
  }
  const boundary = 'tomo-boundary';
  const head = Buffer.from(
    `--${boundary}\r\nContent-Type: application/octet-stream; transfer-syntax=1.2.840.10008.1.2.1\r\nContent-Length: ${pixelBytes.length}\r\n\r\n`,
  );
  const tail = Buffer.from(`\r\n--${boundary}--\r\n`);
  return Buffer.concat([head, pixelBytes, tail]);
}

function collectErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on('pageerror', (err) => errors.push(`pageerror: ${err.message}`));
  page.on('console', (msg) => {
    if (msg.type() === 'error') {
      errors.push(`console.error: ${msg.text()}`);
    }
  });
  return errors;
}

const MOCK_STUDIES = [
  {
    study_instance_uid: STUDY_UID,
    patient_id: 'PAT-ONC-001',
    patient_name: 'Rivera^Elena',
    accession_number: 'ACC-CT-2026-0142',
    study_date: '20261115',
    study_description: 'CT Chest w/ Contrast - Pulmonary Nodule Surveillance',
    modalities: ['CT', 'SR'],
    max_score: 4.12,
    series: [
      {
        study_instance_uid: STUDY_UID,
        series_instance_uid: CT_SERIES_UID,
        patient_id: 'PAT-ONC-001',
        patient_name: 'Rivera^Elena',
        accession_number: 'ACC-CT-2026-0142',
        study_date: '20261115',
        study_description: 'CT Chest w/ Contrast - Pulmonary Nodule Surveillance',
        modality: 'CT',
        body_part_examined: 'CHEST',
        series_number: 1,
        series_description: 'Axial Lung 2.5mm RUL Spiculated Nodule',
        instance_count: 1,
        frame_count: 1,
        rows: 64,
        columns: 64,
        spacing_x_mm: 1.25,
        spacing_y_mm: 1.25,
        spacing_z_mm: 2.5,
        window_center_default: -600,
        window_width_default: 1500,
        is_volumetric: false,
        sr_text: '',
        cohort_tags: ['baseline'],
        thumbnail_url: `/api/series/${STUDY_UID}/${CT_SERIES_UID}/thumbnail`,
        score: 4.12,
      },
      {
        study_instance_uid: STUDY_UID,
        series_instance_uid: SR_SERIES_UID,
        patient_id: 'PAT-ONC-001',
        patient_name: 'Rivera^Elena',
        accession_number: 'ACC-CT-2026-0142',
        study_date: '20261115',
        study_description: 'CT Chest w/ Contrast - Pulmonary Nodule Surveillance',
        modality: 'SR',
        body_part_examined: 'CHEST',
        series_number: 2,
        series_description: 'CAD Chest CT Lung-RADS Structured Report',
        instance_count: 1,
        frame_count: 0,
        rows: 0,
        columns: 0,
        spacing_x_mm: 1,
        spacing_y_mm: 1,
        spacing_z_mm: 1,
        window_center_default: 40,
        window_width_default: 400,
        is_volumetric: false,
        sr_text: 'Assessment: Lung-RADS 4B - Suspicious pulmonary malignancy.',
        cohort_tags: [],
        thumbnail_url: null,
        score: 3.9,
      },
    ],
  },
];

test.describe('Tomo Workstation (Hermetic Tier-2 E2E)', () => {
  test.beforeEach(async ({ page }) => {
    let ctTags = ['baseline'];

    await page.route('**/api/stats', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          data_dir: '/tmp/mock',
          embedder: 'local-multimodal-768',
          dimse_move_destinations: ['PACS_ARCHIVE'],
          prefetch_enabled: true,
          prefetch_source_ae: 'PACS_ARCHIVE',
          blob_v2_kind_sample: 'Packed',
          blob_v2_inline_threshold_bytes: 4096,
          available_body_parts: ['CHEST'],
          available_tags: [...ctTags],
          embedding_provenance: {
            active_embedder: 'local-multimodal-768',
            series_by_model: { unknown: 1, 'local-multimodal-768': 1 },
            frames_by_model: { unknown: 1 },
            stale_series_count: 1,
            stale_frames_count: 1,
          },
          series_dataset: {
            exists: true,
            version: 2,
            row_count: 2,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['searchable_text_fts'],
          },
          frames_dataset: {
            exists: true,
            version: 2,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['frames_series_uid_btree'],
          },
        }),
      }),
    );

    await page.route('**/api/studies/*/series/*/tags', async (route) => {
      const url = new URL(route.request().url());
      const parts = url.pathname.split('/');
      const studyUid = decodeURIComponent(parts[3] ?? '');
      const seriesUid = decodeURIComponent(parts[5] ?? '');
      const body = route.request().postDataJSON() as { tags?: string[] };
      ctTags = Array.from(
        new Set((body.tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean)),
      ).sort();
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: studyUid,
          series_instance_uid: seriesUid,
          cohort_tags: ctTags,
        }),
      });
    });

    await page.route('**/api/series/**/thumbnail', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'image/png',
        body: TINY_PNG,
      }),
    );

    await page.route('**/api/studies/**/frames-manifest', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          frames: [
            {
              sop_instance_uid: SOP_UID,
              sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
              instance_number: 1,
              frame_number: 1,
              slice_sort_index: 0,
              rows: 64,
              columns: 64,
              window_center: -600,
              window_width: 1500,
              slice_location: 0,
              ipp_z: 0,
              transfer_syntax_uid: '1.2.840.10008.1.2.1',
            },
          ],
        }),
      }),
    );

    await page.route('**/dicomweb/**/metadata', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/dicom+json',
        body: JSON.stringify([
          {
            '00020010': { vr: 'UI', Value: ['1.2.840.10008.1.2.1'] },
            '00080018': { vr: 'UI', Value: [SOP_UID] },
            '00080060': { vr: 'CS', Value: ['CT'] },
            '00100010': { vr: 'PN', Value: [{ Alphabetic: 'Rivera^Elena' }] },
            '00100020': { vr: 'LO', Value: ['PAT-RIVERA-001'] },
            '00180050': { vr: 'DS', Value: [2.5] },
            '00200013': { vr: 'IS', Value: ['1'] },
            '00200032': { vr: 'DS', Value: [-40, -40, 0] },
            '00200037': { vr: 'DS', Value: [1, 0, 0, 0, 1, 0] },
            '00280002': { vr: 'US', Value: [1] },
            '00280004': { vr: 'CS', Value: ['MONOCHROME2'] },
            '00280010': { vr: 'US', Value: [64] },
            '00280011': { vr: 'US', Value: [64] },
            '00280030': { vr: 'DS', Value: [1.25, 1.25] },
            '00280100': { vr: 'US', Value: [16] },
            '00280101': { vr: 'US', Value: [12] },
            '00280102': { vr: 'US', Value: [11] },
            '00280103': { vr: 'US', Value: [0] },
            '00281050': { vr: 'DS', Value: [-600] },
            '00281051': { vr: 'DS', Value: [1500] },
            '00281052': { vr: 'DS', Value: [-1024] },
            '00281053': { vr: 'DS', Value: [1] },
          },
        ]),
      }),
    );

    await page.route('**/api/studies/**/series/**/archive.zip*', (route) => {
      const url = new URL(route.request().url());
      const deid = url.searchParams.get('deidentify') === 'true';
      const fname = deid ? 'series-deid.zip' : 'series.zip';
      return route.fulfill({
        status: 200,
        contentType: 'application/zip',
        headers: {
          'content-disposition': `attachment; filename="${fname}"`,
        },
        body: Buffer.from([0x50, 0x4b, 0x05, 0x06, ...new Array<number>(18).fill(0)]),
      });
    });

    await page.route('**/dicomweb/**/frames/**', (route) => {
      const isSeg = route.request().url().includes(SEG_SERIES_UID);
      return route.fulfill({
        status: 200,
        contentType:
          'multipart/related; type="application/octet-stream"; boundary="tomo-boundary"',
        body: isSeg
          ? buildSyntheticSegMaskMultipart(64, 64)
          : buildSyntheticFrameMultipart(64, 64),
      });
    });

    await page.route('**/api/studies/**/segmentations', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          referenced_series_instance_uid: CT_SERIES_UID,
          segmentations: [
            {
              seg_series_instance_uid: SEG_SERIES_UID,
              seg_sop_instance_uid: SEG_SOP_UID,
              series_description: 'RUL Spiculated Nodule AI Segmentation',
              segmentation_type: 'BINARY',
              referenced_series_uid: CT_SERIES_UID,
              rows: 64,
              columns: 64,
              segments: [
                {
                  segment_number: 1,
                  segment_label: 'RUL Nodule Solid Core',
                  segment_description: '',
                  color_rgba: [239, 68, 68, 145],
                },
              ],
              frames: [
                {
                  seg_frame_number: 1,
                  segment_number: 1,
                  referenced_sop_instance_uid: SOP_UID,
                  ipp: [-40, -40, 0],
                },
              ],
            },
          ],
        }),
      }),
    );

    await page.route('**/api/studies/**/presentation-states', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ presentation_states: [] }),
      }),
    );

    await page.route('**/api/studies/**/rtstructs', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ rtstructs: [] }),
      }),
    );

    await page.route('**/api/studies/**/documents', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ documents: [] }),
      }),
    );

    await page.route('**/api/studies/**/key-objects', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ key_objects: [] }),
      }),
    );

    await page.route('**/api/sql/saved**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ queries: [] }),
      }),
    );

    await page.route('**/api/studies/**/similar**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          query: {
            study_instance_uid: STUDY_UID,
            series_instance_uid: CT_SERIES_UID,
            sop_instance_uid: SOP_UID,
            frame_number: 1,
          },
          hits: [
            {
              study_instance_uid: STUDY_UID,
              series_instance_uid: CT_SERIES_UID,
              sop_instance_uid: `${CT_SERIES_UID}.24`,
              frame_number: 1,
              slice_sort_index: 0,
              instance_number: 24,
              slice_location: -22.5,
              ipp_z: -22.5,
              modality: 'CT',
              series_description: 'Axial Lung 2.5mm RUL Spiculated Nodule',
              patient_name: 'Rivera^Elena',
              similarity: 0.964,
              distance: 0.036,
            },
          ],
        }),
      }),
    );

    let deleted = false;
    await page.route(`**/api/studies/${STUDY_UID}`, (route) => {
      if (route.request().method() === 'DELETE') {
        deleted = true;
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            study_instance_uid: STUDY_UID,
            series_deleted: 2,
            frames_deleted: 1,
          }),
        });
      }
      return route.continue();
    });

    await page.route('**/api/search**', (route) => {
      if (deleted) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ studies: [] }),
        });
      }
      const url = new URL(route.request().url());
      const mod = url.searchParams.get('modality');
      const tag = url.searchParams.get('tag')?.trim().toLowerCase();
      const liveStudies = MOCK_STUDIES.map((st) => ({
        ...st,
        series: st.series.map((ser) =>
          ser.series_instance_uid === CT_SERIES_UID ? { ...ser, cohort_tags: [...ctTags] } : ser,
        ),
      }));
      const filtered = liveStudies
        .map((st) => ({
          ...st,
          series: st.series.filter(
            (s) => (!mod || s.modality === mod) && (!tag || (s.cohort_tags ?? []).includes(tag)),
          ),
        }))
        .filter((st) => st.series.length > 0);
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ studies: filtered }),
      });
    });

    await page.route('**/api/search/by-image', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          embedder: 'local-multimodal-768',
          query: {
            source_kind: 'image',
            width: 1,
            height: 1,
            text_hint: '',
            modality: null,
          },
          hits: [
            {
              study_instance_uid: STUDY_UID,
              series_instance_uid: CT_SERIES_UID,
              sop_instance_uid: `${CT_SERIES_UID}.24`,
              frame_number: 1,
              slice_sort_index: 0,
              instance_number: 24,
              slice_location: -22.5,
              ipp_z: -22.5,
              modality: 'CT',
              series_description: 'Axial Lung 2.5mm RUL Spiculated Nodule',
              patient_name: 'Rivera^Elena',
              similarity: 0.942,
              distance: 0.058,
            },
          ],
        }),
      }),
    );

    await page.route('**/api/datasets/versions', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          series_latest_version: 2,
          frames_latest_version: 2,
          series: [
            { version: 2, timestamp: '2026-11-28T20:00:00Z', metadata: {} },
            { version: 1, timestamp: '2026-11-28T19:00:00Z', metadata: {} },
          ],
          frames: [
            { version: 2, timestamp: '2026-11-28T20:00:00Z', metadata: {} },
            { version: 1, timestamp: '2026-11-28T19:00:00Z', metadata: {} },
          ],
        }),
      }),
    );

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true,"version":"0.30.0","topics":[]}\n\n',
      }),
    );

    await page.route('**/api/export/**', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'application/x-ndjson; charset=utf-8',
          'Content-Disposition': 'attachment; filename="tomo-frames-v1.ndjson"',
          'X-Lance-Dataset-Version': '1',
        },
        body: '{"study_instance_uid":"1.2.826.0.1.3680043.10.5432.1001"}\n',
      }),
    );

    let jobsList: Array<Record<string, unknown>> = [];
    await page.route('**/api/jobs?**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          jobs: jobsList,
          active_count: jobsList.filter((j) => j.status === 'queued' || j.status === 'running')
            .length,
        }),
      }),
    );

    await page.route('**/api/jobs/job-000001/cancel', (route) => {
      jobsList = jobsList.map((j) =>
        j.id === 'job-000001'
          ? {
              ...j,
              status: 'cancelled',
              progress: { phase: 'cancelled', completed: 1, total: 2, percent: 50 },
            }
          : j,
      );
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(jobsList[0]),
      });
    });

    await page.route('**/api/maintenance/reembed**', (route) => {
      const url = new URL(route.request().url());
      if (url.searchParams.get('async') === 'true') {
        const job = {
          id: 'job-000001',
          kind: 'reembed',
          status: 'running',
          created_at_ms: 1,
          started_at_ms: 2,
          finished_at_ms: null,
          progress: { phase: 'embedding_frames', completed: 1, total: 2, percent: 50 },
          result: null,
          error: null,
        };
        jobsList = [job];
        return route.fulfill({
          status: 202,
          contentType: 'application/json',
          headers: { Location: '/api/jobs/job-000001' },
          body: JSON.stringify(job),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          embedder: 'local-multimodal-768',
          study_uid: null,
          series_reembedded: 2,
          frames_reembedded: 1,
          series_version: 3,
          frames_version: 3,
          duration_ms: 15,
        }),
      });
    });

    await page.route('**/api/maintenance/compact', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          series: { exists: true, version: 3, row_count: 2, fragment_count: 1, fragments_removed: 0, fragments_added: 0, files_removed: 0, files_added: 0, old_versions_removed: 1, bytes_removed: 1024, data_files_removed: 0, deletion_files_removed: 0, index_files_removed: 0 },
          frames: { exists: true, version: 3, row_count: 1, fragment_count: 1, fragments_removed: 0, fragments_added: 0, files_removed: 0, files_added: 0, old_versions_removed: 1, bytes_removed: 2048, data_files_removed: 0, deletion_files_removed: 0, index_files_removed: 0 },
        }),
      }),
    );
  });

  test('renders telemetry, search, SR view, upload modal, Zero Browser Storage, and WCAG 2.2 AA', async ({
    page,
  }) => {
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    await expect(page.getByRole('heading', { name: 'Tomo · Lance v2.2' })).toBeVisible();
    await expect(page.getByText('Blob V2: Packed')).toBeVisible();
    await expect(page.getByText(/Embedder: local-multimodal-768 \(2 stale\)/)).toBeVisible();
    await expect(page.getByText('Rivera^Elena')).toBeVisible();

    // Open Similar Slices panel while CT series is active
    const similarBtn = page.getByRole('button', { name: 'Similar Slices' });
    await expect(similarBtn).toBeEnabled({ timeout: 15_000 });
    await similarBtn.click();
    const similarPanel = page.getByRole('complementary', { name: 'Similar Slices' });
    await expect(similarPanel).toBeVisible();
    await expect(similarPanel.getByText('96.4%')).toBeVisible();

    // Test search mode toggle + search box
    const searchRequests: string[] = [];
    page.on('request', (req) => {
      if (req.url().includes('/api/search')) {
        searchRequests.push(req.url());
      }
    });
    await page.getByRole('searchbox', { name: /search studies/i }).fill('spiculated');
    await page.getByRole('button', { name: 'Vector', exact: true }).click();
    await expect.poll(() => searchRequests.some((u) => u.includes('mode=vector'))).toBe(true);

    // Date & Body Part facet disclosure filtering
    await page.getByText('Date & Body Part Filters').click();
    await page.getByLabel('Body part examined').fill('CHEST');
    await page.getByLabel('Study date from').fill('2026-11-01');
    await page.getByLabel('Study date to').fill('2026-11-30');
    await page.getByRole('button', { name: 'Apply Filters' }).click();
    await expect
      .poll(() =>
        searchRequests.some(
          (u) =>
            u.includes('body_part=CHEST') &&
            u.includes('study_date_from=2026-11-01') &&
            u.includes('study_date_to=2026-11-30'),
        ),
      )
      .toBe(true);

    await page.getByRole('button', { name: 'Hybrid', exact: true }).click();
    await expect(page.getByText(/Showing 1 studies/)).toBeVisible();

    // Toggle DICOM SEG Overlay and verify overlay canvas + interactive controls
    const segBtn = page.getByRole('button', { name: 'SEG Overlay' });
    await expect(segBtn).toBeEnabled({ timeout: 15_000 });
    await segBtn.click();
    await expect(page.getByTestId('seg-overlay-canvas')).toBeVisible();
    const coreToggle = page.getByRole('button', { name: /RUL Nodule Solid Core/i });
    await expect(coreToggle).toBeVisible();
    await expect(coreToggle).toHaveAttribute('aria-pressed', 'true');
    await coreToggle.click();
    await expect(coreToggle).toHaveAttribute('aria-pressed', 'false');
    await coreToggle.click();
    await expect(coreToggle).toHaveAttribute('aria-pressed', 'true');

    const opacitySlider = page.locator('#seg-opacity-slider');
    await expect(opacitySlider).toBeVisible();
    await opacitySlider.fill('60');
    await expect(page.getByText('60%')).toBeVisible();

    // Open Clinical Reports drawer alongside CT viewport & verify copy + Escape close
    const reportsBtn = page.getByRole('button', { name: /Reports \(1\)/i });
    await expect(reportsBtn).toBeVisible();
    await reportsBtn.click();
    const reportsPanel = page.getByRole('complementary', { name: 'Clinical Reports' });
    await expect(reportsPanel).toBeVisible();
    await expect(reportsPanel.getByText(/Lung-RADS 4B/)).toBeVisible();

    const reportsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(reportsA11y.violations).toEqual([]);

    await page.keyboard.press('Escape');
    await expect(reportsPanel).toBeHidden();

    // Open interactive DICOM Header Inspector drawer, search tags, and verify WCAG 2.2 AA
    const headerBtn = page.getByRole('button', { name: 'Header', exact: true });
    await expect(headerBtn).toBeEnabled({ timeout: 15_000 });
    await headerBtn.click();
    const headerPanel = page.getByRole('complementary', { name: 'DICOM Header Tags' });
    await expect(headerPanel).toBeVisible();
    await expect(headerPanel.getByText('(0010,0010)')).toBeVisible();
    await expect(headerPanel.getByText('Rivera^Elena')).toBeVisible();

    const headerSearch = headerPanel.getByRole('searchbox', { name: /Filter DICOM tags/i });
    await headerSearch.fill('SliceThickness');
    await expect(headerPanel.getByText('Showing 1 of 22 tags')).toBeVisible();
    await expect(headerPanel.getByText('2.5')).toBeVisible();

    const headerA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(headerA11y.violations).toEqual([]);

    await page.keyboard.press('Escape');
    await expect(headerPanel).toBeHidden();

    // Verify `h` hotkey toggles DICOM Header Inspector and `?` toggles Keyboard Shortcuts modal
    await page.keyboard.press('h');
    await expect(headerPanel).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(headerPanel).toBeHidden();

    await page.keyboard.press('?');
    const shortcutsDialog = page.getByRole('dialog', { name: 'Keyboard Shortcuts' });
    await expect(shortcutsDialog).toBeVisible();
    await expect(shortcutsDialog.getByText('Toggle DICOM Header Inspector')).toBeVisible();
    const shortcutsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(shortcutsA11y.violations).toEqual([]);
    await shortcutsDialog.getByRole('button', { name: 'Close' }).click();
    await expect(shortcutsDialog).toBeHidden();

    // Verify per-series ZIP & De-ID download actions wire /api/studies/.../series/.../archive.zip
    const [seriesZipDownload] = await Promise.all([
      page.waitForEvent('download'),
      page
        .getByRole('button', { name: /Download series ZIP for Axial Lung 2\.5mm RUL Spiculated Nodule/i })
        .click(),
    ]);
    expect(seriesZipDownload.suggestedFilename()).toBe('series.zip');

    const [seriesDeidDownload] = await Promise.all([
      page.waitForEvent('download'),
      page
        .getByRole('button', { name: /De-ID series ZIP for Axial Lung 2\.5mm RUL Spiculated Nodule/i })
        .click(),
    ]);
    expect(seriesDeidDownload.suggestedFilename()).toBe('series-deid.zip');

    // Verify toolbar ArrowRight / Home roving focus navigation (skipping disabled 3D MPR)
    const stackBtn = page.getByRole('button', { name: '2D Stack' });
    await stackBtn.focus();
    await page.keyboard.press('ArrowRight');
    await expect(page.getByRole('button', { name: 'W/L', exact: true })).toBeFocused();
    await page.keyboard.press('Home');
    await expect(stackBtn).toBeFocused();

    // Open Measurements drawer alongside SEG controls
    const measBtn = page.getByRole('button', { name: /Measurements/i });
    await measBtn.click();
    const measPanel = page.getByRole('complementary', { name: 'Measurements' });
    await expect(measPanel).toBeVisible();

    // WCAG 2.2 AA accessibility audit with Measurements and SEG Overlay expanded
    const a11yResults = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(a11yResults.violations).toEqual([]);

    await measPanel.getByRole('button', { name: 'Close' }).click();
    await expect(measPanel).toBeHidden();

    // Verify modality filter and SR view
    await page.getByRole('button', { name: 'SR', exact: true }).click();
    await expect(page.getByText(/Lung-RADS 4B/)).toBeVisible();

    await page.getByRole('button', { name: 'ALL', exact: true }).click();
    await page.getByRole('button', { name: 'Clear Search' }).click();

    // Native <dialog> open, De-identify PHI checkbox check, and Esc / Cancel close
    await page.getByRole('button', { name: 'Upload DICOM' }).click();
    const dialog = page.getByRole('dialog', { name: /Ingest DICOM Files/i });
    await expect(dialog).toBeVisible();
    const deidCheckbox = dialog.getByRole('checkbox', {
      name: /De-identify PHI \(DICOM PS3\.15 Basic Profile\)/i,
    });
    await expect(deidCheckbox).toBeVisible();
    await deidCheckbox.check();
    await expect(deidCheckbox).toBeChecked();
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toBeHidden();

    // Lakehouse Cohort Export & Lance Time-Travel modal + WCAG 2.2 AA check
    await page.getByRole('button', { name: 'Export Cohort' }).click();
    const exportDialog = page.getByRole('dialog', {
      name: /Export Lakehouse Cohort \(Time-Travel\)/i,
    });
    await expect(exportDialog).toBeVisible();
    await exportDialog.getByRole('radio', { name: 'Frames Cohort' }).check();
    await exportDialog.getByRole('radio', { name: 'NDJSON' }).check();
    const versionSelect = exportDialog.getByLabel('Lance snapshot version');
    await expect(versionSelect).toBeEnabled();
    await versionSelect.selectOption('1');

    const exportA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(exportA11y.violations).toEqual([]);

    await exportDialog.getByRole('button', { name: 'Download Cohort' }).click();
    await expect(exportDialog).toBeHidden();
    await expect(
      page.getByText('Exported frames cohort (tomo-frames-v1.ndjson, Lance v1).'),
    ).toBeVisible();

    // Visual Search (Image-to-Archive) modal + WCAG 2.2 AA check + click-to-jump
    await page.getByRole('button', { name: 'Visual Search' }).click();
    const visualDialog = page.getByRole('dialog', {
      name: /Visual Search \(Image-to-Archive\)/i,
    });
    await expect(visualDialog).toBeVisible();
    await visualDialog.locator('#visual-search-file').setInputFiles({
      name: 'query.png',
      mimeType: 'image/png',
      buffer: TINY_PNG,
    });
    await visualDialog.getByRole('button', { name: 'Find Matching Slices' }).click();
    await expect(visualDialog.getByText('94.2%')).toBeVisible();

    const visualA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(visualA11y.violations).toEqual([]);

    await visualDialog.locator('.visual-hit-btn').first().click();
    await expect(visualDialog).toBeHidden();

    // Lance Maintenance & Re-Embedding modal + WCAG 2.2 AA check
    await page.getByRole('button', { name: 'Maintenance' }).click();
    const maintDialog = page.getByRole('dialog', {
      name: /Lance Maintenance & Embeddings/i,
    });
    await expect(maintDialog).toBeVisible();
    await expect(maintDialog.getByText(/1 stale series · 1 stale frames/)).toBeVisible();

    const maintA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(maintA11y.violations).toEqual([]);

    await maintDialog
      .getByRole('checkbox', { name: /Only re-embed stale vectors/i })
      .check();

    // Launch background job -> progress bar renders -> Axe WCAG 2.2 AA check -> cancel
    await maintDialog.getByRole('button', { name: 'Run in Background' }).click();
    const jobCard = maintDialog.locator('.job-card').first();
    await expect(jobCard).toBeVisible();
    await expect(jobCard.getByRole('progressbar')).toHaveAttribute('value', '50');
    const jobsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(jobsA11y.violations).toEqual([]);
    await jobCard.getByRole('button', { name: 'Cancel' }).click();
    await expect(jobCard.getByText('cancelled', { exact: true })).toBeVisible();

    const reembedReqPromise = page.waitForRequest(
      (req) =>
        req.url().includes('/api/maintenance/reembed') &&
        !req.url().includes('async=true') &&
        req.method() === 'POST',
    );
    await maintDialog.getByRole('button', { name: 'Re-embed Vectors' }).click();
    const reembedReq = await reembedReqPromise;
    expect(reembedReq.postDataJSON()).toMatchObject({ only_stale: true });
    await expect(maintDialog).toBeHidden();
    await expect(
      page.getByText(/Re-embedded 2 series \(1 frames\) with local-multimodal-768/),
    ).toBeVisible();

    // Two-step study deletion flow + WCAG 2.2 AA check during Delete Confirm state
    await page.getByRole('button', { name: /Delete study Rivera\^Elena/i }).click();
    const confirmDeleteBtn = page.getByRole('button', { name: /Confirm delete Rivera\^Elena/i });
    await expect(confirmDeleteBtn).toBeVisible();

    const confirmA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(confirmA11y.violations).toEqual([]);

    await confirmDeleteBtn.click();
    await expect(page.getByText(/Deleted study \(2 series, 1 frames\)/)).toBeVisible();
    await expect(page.getByRole('heading', { name: 'No DICOM Series Selected' })).toBeVisible();
    await expect(page.getByRole('list', { name: 'DICOM Studies' }).locator('li')).toHaveCount(0);

    // Verify no PHI/state is written to browser storage
    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });

    expect(errors).toEqual([]);
  });

  test('renders Cohort Tags drawer and 2-Up Compare view mode with sync toggles, Axe WCAG 2.2 AA, and Zero Browser Storage', async ({
    page,
  }) => {
    const MR_STUDY_UID = '1.2.826.0.1.3680043.10.5432.2001';
    const MR_SERIES_UID = '1.2.826.0.1.3680043.10.5432.2001.1';
    let ctTags2 = ['baseline'];
    const deletedSeriesUids = new Set<string>();
    const buildTwoStudies = () => [
      ...MOCK_STUDIES.map((st) => ({
        ...st,
        series: st.series
          .filter((ser) => !deletedSeriesUids.has(ser.series_instance_uid))
          .map((ser) =>
            ser.series_instance_uid === CT_SERIES_UID ? { ...ser, cohort_tags: [...ctTags2] } : ser,
          ),
      })),
      {
        study_instance_uid: MR_STUDY_UID,
        patient_id: 'PAT-NEURO-002',
        patient_name: 'Chen^Marcus',
        accession_number: 'ACC-MR-2026-0819',
        study_date: '20261118',
        study_description: 'MRI Brain w/o+w/ Contrast - Glioblastoma Surveillance',
        modalities: ['MR'],
        max_score: 3.5,
        series: [
          {
            study_instance_uid: MR_STUDY_UID,
            series_instance_uid: MR_SERIES_UID,
            patient_id: 'PAT-NEURO-002',
            patient_name: 'Chen^Marcus',
            accession_number: 'ACC-MR-2026-0819',
            study_date: '20261118',
            study_description: 'MRI Brain w/o+w/ Contrast - Glioblastoma Surveillance',
            modality: 'MR',
            body_part_examined: 'BRAIN',
            series_number: 1,
            series_description: 'Axial T1+C Frontal Lesion',
            instance_count: 1,
            frame_count: 1,
            rows: 64,
            columns: 64,
            spacing_x_mm: 1,
            spacing_y_mm: 1,
            spacing_z_mm: 2.5,
            window_center_default: 420,
            window_width_default: 850,
            is_volumetric: false,
            sr_text: '',
            cohort_tags: ['neuro-followup'],
            thumbnail_url: `/api/series/${MR_STUDY_UID}/${MR_SERIES_UID}/thumbnail`,
            score: 3.5,
          },
        ],
      },
    ];

    await page.route('**/api/studies/*/series/*/tags', async (route) => {
      const url = new URL(route.request().url());
      const parts = url.pathname.split('/');
      const studyUid = decodeURIComponent(parts[3] ?? '');
      const seriesUid = decodeURIComponent(parts[5] ?? '');
      const body = route.request().postDataJSON() as { tags?: string[] };
      ctTags2 = Array.from(
        new Set((body.tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean)),
      ).sort();
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: studyUid,
          series_instance_uid: seriesUid,
          cohort_tags: ctTags2,
        }),
      });
    });

    await page.route('**/api/tags/bulk', async (route) => {
      const body = route.request().postDataJSON() as {
        series?: Array<{ study_instance_uid: string; series_instance_uid: string }>;
        add_tags?: string[];
        remove_tags?: string[];
      };
      const addSet = (body.add_tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean);
      const removeSet = new Set(
        (body.remove_tags ?? []).map((t) => t.trim().toLowerCase()).filter(Boolean),
      );
      const merged = new Set(ctTags2);
      for (const t of removeSet) merged.delete(t);
      for (const t of addSet) merged.add(t);
      ctTags2 = Array.from(merged).sort();
      const matched = body.series?.length ?? 0;
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          series_matched: matched,
          series_updated: matched,
          series_missing: 0,
          series_version: 4,
          added_tags: addSet,
          removed_tags: Array.from(removeSet),
        }),
      });
    });

    await page.route('**/api/audit**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          enabled: true,
          path: '/data/audit.ndjson',
          chain_valid: true,
          total_entries: 1,
          entries: [
            {
              seq: 1,
              timestamp_unix_ms: 1700000000000,
              event: 'bulk_tags_updated',
              outcome: 'ok',
              actor_role: 'admin',
              actor_fingerprint: 'tok:112233445566',
              details: { series_updated: 2 },
              prev_hash: '0'.repeat(64),
              entry_hash: 'f'.repeat(64),
            },
          ],
        }),
      }),
    );

    await page.route('**/api/studies/*/archive.zip**', (route) => {
      const url = new URL(route.request().url());
      const isDeid = url.searchParams.get('deidentify') === 'true';
      const filename = isDeid
        ? 'tomo-study-test-deid.zip'
        : 'tomo-study-test.zip';
      return route.fulfill({
        status: 200,
        contentType: 'application/zip',
        headers: {
          'Content-Disposition': `attachment; filename="${filename}"`,
        },
        body: Buffer.from([0x50, 0x4b, 0x05, 0x06, ...new Array(18).fill(0)]),
      });
    });

    await page.route('**/api/studies/*/series/*', (route) => {
      if (route.request().method() === 'DELETE') {
        const url = new URL(route.request().url());
        const parts = url.pathname.split('/');
        const studyUid = decodeURIComponent(parts[3] ?? '');
        const seriesUid = decodeURIComponent(parts[5] ?? '');
        deletedSeriesUids.add(seriesUid);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            study_instance_uid: studyUid,
            series_instance_uid: seriesUid,
            series_deleted: 1,
            frames_deleted: 1,
          }),
        });
      }
      return route.continue();
    });

    await page.route('**/api/studies/*/route', async (route) => {
      const url = new URL(route.request().url());
      const parts = url.pathname.split('/');
      const studyUid = decodeURIComponent(parts[3] ?? '');
      const body = route.request().postDataJSON() as {
        destination_ae?: string;
        series_uid?: string;
      };
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: studyUid,
          series_instance_uid: body.series_uid ?? null,
          destination_ae: body.destination_ae ?? 'PACS_ARCHIVE',
          instances_total: 1,
          instances_sent: 1,
          instances_failed: 0,
          status: 'ok',
        }),
      });
    });

    await page.route('**/api/maintenance/retention', async (route) => {
      const body = route.request().postDataJSON() as {
        dry_run?: boolean;
        compact_after?: boolean;
        exclude_tags?: string[];
      };
      const isDryRun = body.dry_run !== false;
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          dry_run: isDryRun,
          cutoff_date: '20250101',
          excluded_tags: body.exclude_tags ?? ['validated', 'baseline'],
          matched_studies: 1,
          protected_by_tags: 1,
          deleted_studies: isDryRun ? 0 : 1,
          deleted_series: isDryRun ? 0 : 1,
          deleted_frames: isDryRun ? 0 : 1,
          compacted: !isDryRun && Boolean(body.compact_after),
          candidates: [
            {
              study_instance_uid: MR_STUDY_UID,
              patient_id: 'PAT-NEURO-002',
              study_date: '20241118',
              modalities: ['MR'],
              series_count: 1,
              frame_count: 1,
            },
          ],
        }),
      });
    });

    await page.route('**/api/jobs', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ jobs: [], active_count: 0 }),
      }),
    );

    await page.route('**/api/search**', (route) => {
      const url = new URL(route.request().url());
      const tag = url.searchParams.get('tag')?.trim().toLowerCase();
      const filtered = tag
        ? buildTwoStudies()
            .map((st) => ({
              ...st,
              series: st.series.filter((s) => (s.cohort_tags ?? []).includes(tag)),
            }))
            .filter((st) => st.series.length > 0)
        : buildTwoStudies();
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ studies: filtered }),
      });
    });

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    // 1. Cohort Tags drawer: add tag, remove tag, verify sidebar tag chip, Axe WCAG 2.2 AA
    const tagsBtn = page.getByRole('button', { name: /Tags \(1\)/i });
    await expect(tagsBtn).toBeVisible({ timeout: 15_000 });
    await tagsBtn.click();
    const tagsPanel = page.getByRole('complementary', { name: 'Cohort Tags' });
    await expect(tagsPanel).toBeVisible();
    await tagsPanel.locator('#cohort-tag-input').fill('lung-rads-4b');
    await tagsPanel.getByRole('button', { name: 'Add Tag' }).click();
    await expect(tagsPanel.getByText('lung-rads-4b')).toBeVisible();

    const tagsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(tagsA11y.violations).toEqual([]);

    await tagsPanel.getByRole('button', { name: 'Remove tag baseline' }).click();
    await expect(tagsPanel.getByRole('button', { name: 'Remove tag baseline' })).toBeHidden();
    await tagsPanel.getByRole('button', { name: 'Close' }).click();
    await expect(tagsPanel).toBeHidden();

    // 1b. Bulk Tag Matching Series modal + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'Tag Matching' }).click();
    const bulkDialog = page.getByRole('dialog', { name: 'Bulk Tag Matching Series' });
    await expect(bulkDialog).toBeVisible();
    const bulkA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(bulkA11y.violations).toEqual([]);

    await bulkDialog.getByLabel('Add tags (comma-separated)').fill('batch-v1');
    await bulkDialog.getByRole('button', { name: 'Apply Bulk Tags' }).click();
    await expect(bulkDialog).toBeHidden();
    await expect(page.getByText(/Bulk tagged 2\/2 series \(series v4\)\./)).toBeVisible();
    await expect(
      page.getByRole('button', {
        name: /Axial Lung 2\.5mm RUL Spiculated Nodule.*batch-v1/i,
      }),
    ).toBeVisible();

    // 1c. Admin Audit Log inspector modal (Axe WCAG 2.2 AA) & Study ZIP download
    await page.getByRole('button', { name: 'Audit Log' }).click();
    const auditDialog = page.getByRole('dialog', { name: 'Security Audit Log' });
    await expect(auditDialog).toBeVisible();
    await expect(auditDialog.getByText('SHA-256 Chain Verified (1 entries)')).toBeVisible();
    await expect(auditDialog.getByText('bulk_tags_updated')).toBeVisible();
    const auditA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(auditA11y.violations).toEqual([]);
    await auditDialog.getByRole('button', { name: 'Close' }).click();
    await expect(auditDialog).toBeHidden();

    await page.getByRole('button', { name: /Download ZIP for Rivera\^Elena/i }).click();
    await expect(
      page.getByText(/Downloaded study ZIP archive \(tomo-study-test\.zip\)\./),
    ).toBeVisible();

    await page.getByRole('button', { name: /De-ID ZIP for Rivera\^Elena/i }).click();
    await expect(
      page.getByText(
        /Downloaded de-identified study ZIP archive \(tomo-study-test-deid\.zip\)\./,
      ),
    ).toBeVisible();

    // Two-step series deletion on SR series row (Cancel, then Confirm) while keeping CT series
    const deleteSrBtn = page.getByRole('button', {
      name: /Delete series CAD Chest CT Lung-RADS Structured Report/i,
    });
    await deleteSrBtn.click();
    const confirmSrGroup = page.getByRole('group', {
      name: /Confirm delete series CAD Chest CT Lung-RADS Structured Report/i,
    });
    await expect(confirmSrGroup).toBeVisible();
    await confirmSrGroup.getByRole('button', { name: 'Cancel' }).click();
    await expect(deleteSrBtn).toBeVisible();

    await deleteSrBtn.click();
    await page
      .getByRole('button', {
        name: /Confirm delete series CAD Chest CT Lung-RADS Structured Report/i,
      })
      .click();
    await expect(page.getByText(/Deleted series \(1 frames\)\./)).toBeVisible();
    await expect(page.getByText(/CAD Chest CT Lung-RADS Structured Report/)).toBeHidden();

    // 1d. Send Study to PACS modal + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: /Send to PACS for Rivera\^Elena/i }).click();
    const routeDialog = page.getByRole('dialog', { name: 'Send Study to PACS' });
    await expect(routeDialog).toBeVisible();
    const routeA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(routeA11y.violations).toEqual([]);
    await routeDialog.getByLabel('Destination AE Title').selectOption('PACS_ARCHIVE');
    await routeDialog.getByRole('button', { name: 'Send via C-STORE' }).click();
    await expect(routeDialog).toBeHidden();
    await expect(page.getByText(/Routed 1\/1 instances to PACS_ARCHIVE \(ok\)\./)).toBeVisible();

    // 1e. Maintenance Retention Policy dry-run preview & apply + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'Maintenance' }).click();
    const maintDialog2 = page.getByRole('dialog', { name: 'Lance Maintenance & Embeddings' });
    await expect(maintDialog2).toBeVisible();
    await maintDialog2.getByRole('button', { name: 'Preview Retention (Dry Run)' }).click();
    await expect(maintDialog2.getByText(/1 eligible · 1 protected by tags/)).toBeVisible();
    const retentionA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(retentionA11y.violations).toEqual([]);
    await maintDialog2.getByRole('button', { name: 'Apply Retention' }).click();
    await expect(maintDialog2).toBeHidden();
    await expect(page.getByText(/Retention applied \(20250101\): deleted 1 studies/)).toBeVisible();

    // 2. 2-Up Compare view mode + sync toggles + Axe WCAG 2.2 AA
    const compareBtn = page.getByRole('button', { name: 'Compare', exact: true });
    await expect(compareBtn).toBeEnabled({ timeout: 15_000 });
    await compareBtn.click();

    await expect(page.getByRole('region', { name: '2-Up Comparison Controls' })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Primary Comparison Viewport' })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Secondary Comparison Viewport' })).toBeVisible();

    const syncScrollBtn = page.getByRole('button', { name: 'Sync Scroll', exact: true });
    const syncWlBtn = page.getByRole('button', { name: 'Sync W/L', exact: true });
    await expect(syncScrollBtn).toHaveAttribute('aria-pressed', 'true');
    await expect(syncWlBtn).toHaveAttribute('aria-pressed', 'false');
    await syncWlBtn.click();
    await expect(syncWlBtn).toHaveAttribute('aria-pressed', 'true');

    const compareA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(compareA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(errors).toEqual([]);
  });

  test('enforces scoped read-only RBAC UI state with Role badge, Axe WCAG 2.2 AA, and Zero Browser Storage', async ({
    page,
  }) => {
    await page.route('**/api/stats', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          data_dir: '/tmp/mock',
          embedder: 'local-multimodal-768',
          auth_enabled: true,
          rbac_enabled: true,
          current_role: 'read',
          audit_sink_enabled: true,
          dimse_move_destinations: ['PACS_ARCHIVE'],
          blob_v2_kind_sample: 'Packed',
          blob_v2_inline_threshold_bytes: 4096,
          available_body_parts: ['CHEST'],
          available_tags: ['baseline'],
          embedding_provenance: {
            active_embedder: 'local-multimodal-768',
            series_by_model: { 'local-multimodal-768': 2 },
            frames_by_model: { 'local-multimodal-768': 1 },
            stale_series_count: 0,
            stale_frames_count: 0,
          },
          series_dataset: {
            exists: true,
            version: 2,
            row_count: 2,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['searchable_text_fts'],
          },
          frames_dataset: {
            exists: true,
            version: 2,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['frames_series_uid_btree'],
          },
        }),
      }),
    );

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    await expect(page.getByText('Role: read')).toBeVisible({ timeout: 15_000 });
    await expect(page.getByText('Audit: NDJSON')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Seed 3D Phantoms' })).toBeDisabled();
    await expect(page.getByRole('button', { name: 'Upload DICOM' })).toBeDisabled();
    await expect(page.getByRole('button', { name: 'Maintenance' })).toBeDisabled();
    await expect(page.getByRole('button', { name: 'Audit Log' })).toBeDisabled();
    await expect(page.getByRole('button', { name: 'Tag Matching' })).toBeDisabled();
    await expect(page.getByRole('button', { name: /Delete study Rivera\^Elena/i })).toBeDisabled();
    await expect(
      page.getByRole('button', {
        name: /Delete series Axial Lung 2\.5mm RUL Spiculated Nodule/i,
      }),
    ).toBeDisabled();
    await expect(page.getByRole('button', { name: /Send to PACS for Rivera\^Elena/i })).toBeDisabled();
    await expect(page.getByRole('button', { name: /Download ZIP for Rivera\^Elena/i })).toBeEnabled();
    await expect(page.getByRole('button', { name: /De-ID ZIP for Rivera\^Elena/i })).toBeEnabled();
    await expect(page.getByRole('button', { name: 'Export Cohort' })).toBeEnabled();
    await expect(page.getByRole('button', { name: 'Visual Search' })).toBeEnabled();

    await page.getByRole('button', { name: /Tags \(1\)/i }).click();
    const tagsPanel = page.getByRole('complementary', { name: 'Cohort Tags' });
    await expect(tagsPanel).toBeVisible();
    await expect(tagsPanel.getByRole('button', { name: 'Add Tag' })).toBeDisabled();
    await expect(tagsPanel.getByRole('button', { name: 'Remove tag baseline' })).toBeDisabled();

    const rbacA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(rbacA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(errors).toEqual([]);
  });

  test('Lakehouse SQL Explorer runs read-only presets, displays results, and handles errors with WCAG 2.2 AA compliance', async ({
    page,
  }) => {
    let sqlCallCount = 0;
    await page.route('**/api/sql', async (route) => {
      sqlCallCount += 1;
      const body = route.request().postDataJSON() as { sql?: string; max_rows?: number };
      if ((body.sql ?? '').toUpperCase().includes('DROP')) {
        await route.fulfill({
          status: 400,
          contentType: 'application/json',
          body: JSON.stringify({ error: 'statement DROP is not permitted: query is read-only' }),
        });
        return;
      }
      await route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          columns: [
            { name: 'modality', data_type: 'Utf8' },
            { name: 'frames', data_type: 'Int64' },
            { name: 'z_min_mm', data_type: 'Float64' },
          ],
          rows: [
            ['CT', 64, -80.0],
            ['MR', 48, -72.0],
          ],
          row_count: 2,
          truncated: false,
          elapsed_ms: 6,
          series_version: null,
          frames_version: null,
        }),
      });
    });

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    const openBtn = page.getByRole('button', { name: 'SQL Explorer' });
    await expect(openBtn).toBeEnabled({ timeout: 15_000 });
    await openBtn.click();

    const dialog = page.getByRole('dialog', { name: 'Lakehouse SQL Explorer' });
    await expect(dialog).toBeVisible();

    await dialog.getByRole('button', { name: '3D Geometry QC' }).click();
    await expect(dialog.getByLabel(/SQL Statement/i)).toHaveValue(/JOIN dicom_frames/i);

    await dialog.getByRole('button', { name: 'Run Query' }).click();
    await expect(dialog.getByText('2 rows in 6 ms')).toBeVisible();
    await expect(dialog.getByRole('columnheader', { name: 'modality' })).toBeVisible();
    await expect(dialog.getByRole('rowheader', { name: 'CT' })).toBeVisible();
    await expect(dialog.getByRole('cell', { name: '64' })).toBeVisible();
    await expect(dialog.getByRole('button', { name: 'Download CSV' })).toBeEnabled();
    await expect(dialog.getByRole('button', { name: 'Download JSON' })).toBeEnabled();

    const sqlA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(sqlA11y.violations).toEqual([]);

    await dialog.getByLabel(/SQL Statement/i).fill('DROP TABLE dicom_series');
    await dialog.getByRole('button', { name: 'Run Query' }).click();
    await expect(dialog.getByRole('alert')).toContainText('statement DROP is not permitted');
    expect(sqlCallCount).toBe(2);

    await dialog.getByRole('button', { name: 'Close' }).click();
    await expect(dialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(
      errors.filter((msg) => !msg.includes('status of 400 (Bad Request)')),
    ).toEqual([]);
  });

  test('Clinical Reports badges and 1-click Copy WADO-RS / WADO-URI buttons work with WCAG 2.2 AA', async ({
    page,
  }) => {
    await page.addInitScript(() => {
      const copied: string[] = [];
      (window as unknown as { __copiedUrls: string[] }).__copiedUrls = copied;
      Object.defineProperty(navigator, 'clipboard', {
        configurable: true,
        value: {
          writeText: async (txt: string) => {
            copied.push(txt);
          },
        },
      });
    });

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    const reportsBtn = page.getByRole('button', { name: /Reports \(1\)/i });
    await expect(reportsBtn).toBeEnabled({ timeout: 15_000 });
    await reportsBtn.click();

    const reportsPanel = page.getByRole('complementary', { name: 'Clinical Reports' });
    await expect(reportsPanel).toBeVisible();
    await expect(reportsPanel.getByText(/1 finding · 1 quantitative badge/i)).toBeVisible();
    await expect(reportsPanel.locator('.sr-badge', { hasText: 'Lung-RADS 4B' })).toBeVisible();

    const copyWadoRsBtn = page.getByRole('button', { name: 'Copy WADO-RS', exact: true });
    const copyWadoUriBtn = page.getByRole('button', { name: 'Copy WADO-URI', exact: true });
    await expect(copyWadoRsBtn).toBeEnabled();
    await expect(copyWadoUriBtn).toBeEnabled({ timeout: 15_000 });

    await copyWadoRsBtn.click();
    await expect(page.getByText('Copied WADO-RS URL')).toBeVisible();

    await copyWadoUriBtn.click();
    await expect(page.getByText('Copied WADO-URI URL')).toBeVisible();

    const copiedUrls = await page.evaluate(
      () => (window as unknown as { __copiedUrls: string[] }).__copiedUrls,
    );
    expect(copiedUrls).toHaveLength(2);
    expect(copiedUrls[0]).toContain(`/dicomweb/studies/${STUDY_UID}/series/${CT_SERIES_UID}/metadata`);
    expect(copiedUrls[1]).toContain('/wado?requestType=WADO');
    expect(copiedUrls[1]).toContain(`objectUID=${SOP_UID}`);

    const uxA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(uxA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(errors).toEqual([]);
  });

  test('manages Admin Event Webhooks modal (register, test, remove) with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    const targets: Array<{
      id: string;
      url: string;
      has_secret: boolean;
      events: string[];
      max_retries: number;
      timeout_ms: number;
    }> = [];
    const deliveries: Array<{
      delivery_id: string;
      target_id: string;
      url: string;
      event: string;
      status_code: number | null;
      attempts: number;
      ok: boolean;
      error: string | null;
      timestamp_unix_secs: number;
    }> = [];

    await page.route('**/api/webhooks/*/test', (route) => {
      const url = new URL(route.request().url());
      const id = decodeURIComponent(url.pathname.split('/')[3] ?? 'wh-0001');
      const target = targets.find((t) => t.id === id);
      const rec = {
        delivery_id: `dlv-00000${deliveries.length + 1}`,
        target_id: id,
        url: target?.url ?? 'https://ai.example.org/hooks/tomo',
        event: 'webhook.test',
        status_code: 200,
        attempts: 1,
        ok: true,
        error: null,
        timestamp_unix_secs: 1700000000,
      };
      deliveries.unshift(rec);
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify(rec),
      });
    });

    await page.route('**/api/webhooks/*', (route) => {
      if (route.request().method() === 'DELETE') {
        const url = new URL(route.request().url());
        const id = decodeURIComponent(url.pathname.split('/')[3] ?? '');
        const idx = targets.findIndex((t) => t.id === id);
        const removed = idx >= 0 ? targets.splice(idx, 1)[0] : null;
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify(removed),
        });
      }
      return route.continue();
    });

    await page.route('**/api/webhooks', async (route) => {
      if (route.request().method() === 'POST') {
        const body = route.request().postDataJSON() as {
          url: string;
          secret?: string;
          events?: string[];
        };
        const created = {
          id: `wh-000${targets.length + 1}`,
          url: body.url,
          has_secret: Boolean(body.secret),
          events: body.events ?? ['study.ingested'],
          max_retries: 3,
          timeout_ms: 5000,
        };
        targets.push(created);
        return route.fulfill({
          status: 201,
          contentType: 'application/json',
          body: JSON.stringify(created),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          targets,
          deliveries,
          supported_events: [
            'study.ingested',
            'sr.created',
            'study.deleted',
            'series.deleted',
            'retention.completed',
            'webhook.test',
          ],
        }),
      });
    });

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    const openBtn = page.getByRole('button', { name: /^Webhooks/ });
    await expect(openBtn).toBeEnabled({ timeout: 15_000 });
    await openBtn.click();

    const dialog = page.getByRole('dialog', { name: 'Event-Driven AI Pipeline Webhooks' });
    await expect(dialog).toBeVisible();

    await dialog.getByLabel(/Endpoint URL/i).fill('https://ai.example.org/hooks/tomo');
    await dialog.getByLabel(/HMAC-SHA256 Secret/i).fill('super-secret-signing-key');
    await dialog.getByRole('button', { name: 'Register Webhook' }).click();

    await expect(dialog.getByRole('rowheader', { name: 'wh-0001' })).toBeVisible();
    await expect(dialog.getByText('https://ai.example.org/hooks/tomo')).toBeVisible();
    await expect(dialog.getByText('HMAC-SHA256', { exact: true })).toBeVisible();

    await dialog.getByRole('button', { name: 'Test', exact: true }).click();
    await expect(dialog.getByRole('rowheader', { name: 'dlv-000001' })).toBeVisible();
    await expect(dialog.getByText('OK (200)')).toBeVisible();

    const webhooksA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(webhooksA11y.violations).toEqual([]);

    await dialog.getByRole('button', { name: 'Remove', exact: true }).click();
    await expect(dialog.getByText('No webhook endpoints registered.')).toBeVisible();

    await dialog.getByRole('button', { name: 'Close' }).click();
    await expect(dialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(errors).toEqual([]);
  });

  test('applies Hanging Protocol (CT Chest Oncology) and renders 3D Volume Rendering (VOLUME_3D) with Axe WCAG 2.2 AA', async ({
    page,
  }) => {
    const VOL_STUDY = '1.2.826.0.1.3680043.10.5432.3001';
    const VOL_SERIES = '1.2.826.0.1.3680043.10.5432.3001.1';
    const VOL_SR_SERIES = '1.2.826.0.1.3680043.10.5432.3001.2';

    const volumetricStudies = [
      {
        study_instance_uid: VOL_STUDY,
        patient_id: 'PAT-VR-001',
        patient_name: 'Solis^Mateo',
        accession_number: 'ACC-VR-2026',
        study_date: '20261120',
        study_description: 'CT Chest w/ Contrast - Oncology VR Protocol',
        modalities: ['CT', 'SR'],
        max_score: 4.5,
        series: [
          {
            study_instance_uid: VOL_STUDY,
            series_instance_uid: VOL_SERIES,
            patient_id: 'PAT-VR-001',
            patient_name: 'Solis^Mateo',
            accession_number: 'ACC-VR-2026',
            study_date: '20261120',
            study_description: 'CT Chest w/ Contrast - Oncology VR Protocol',
            modality: 'CT',
            body_part_examined: 'CHEST',
            series_number: 1,
            series_description: 'Axial Thin Lung 2.5mm',
            instance_count: 3,
            frame_count: 3,
            rows: 64,
            columns: 64,
            spacing_x_mm: 1,
            spacing_y_mm: 1,
            spacing_z_mm: 2.5,
            window_center_default: -600,
            window_width_default: 1500,
            is_volumetric: true,
            sr_text: '',
            cohort_tags: ['oncology'],
            thumbnail_url: `/api/series/${VOL_STUDY}/${VOL_SERIES}/thumbnail`,
            score: 4.5,
          },
          {
            study_instance_uid: VOL_STUDY,
            series_instance_uid: VOL_SR_SERIES,
            patient_id: 'PAT-VR-001',
            patient_name: 'Solis^Mateo',
            accession_number: 'ACC-VR-2026',
            study_date: '20261120',
            study_description: 'CT Chest w/ Contrast - Oncology VR Protocol',
            modality: 'SR',
            body_part_examined: 'CHEST',
            series_number: 2,
            series_description: 'Oncology Chest CT Report',
            instance_count: 1,
            frame_count: 0,
            rows: 0,
            columns: 0,
            spacing_x_mm: 1,
            spacing_y_mm: 1,
            spacing_z_mm: 1,
            window_center_default: 40,
            window_width_default: 400,
            is_volumetric: false,
            sr_text: 'Finding: 12.0 mm RUL nodule. Assessment: Lung-RADS 4A.',
            cohort_tags: [],
            thumbnail_url: null,
            score: 3.1,
          },
        ],
      },
    ];

    await page.route('**/api/search**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ studies: volumetricStudies }),
      }),
    );

    await page.route(`**/api/studies/${VOL_STUDY}/series/${VOL_SERIES}/frames-manifest`, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          frames: [1, 2, 3].map((idx) => ({
            sop_instance_uid: `${VOL_SERIES}.${idx}`,
            sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
            instance_number: idx,
            frame_number: 1,
            slice_sort_index: idx - 1,
            rows: 64,
            columns: 64,
            window_center: -600,
            window_width: 1500,
            slice_location: (idx - 1) * 2.5,
            ipp_z: (idx - 1) * 2.5,
            transfer_syntax_uid: '1.2.840.10008.1.2.1',
          })),
        }),
      }),
    );

    await page.route(`**/dicomweb/studies/${VOL_STUDY}/series/${VOL_SERIES}/metadata`, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/dicom+json',
        body: JSON.stringify(
          [1, 2, 3].map((idx) => ({
            '00020010': { vr: 'UI', Value: ['1.2.840.10008.1.2.1'] },
            '00080016': { vr: 'UI', Value: ['1.2.840.10008.5.1.4.1.1.2'] },
            '00080018': { vr: 'UI', Value: [`${VOL_SERIES}.${idx}`] },
            '00080060': { vr: 'CS', Value: ['CT'] },
            '0020000D': { vr: 'UI', Value: [VOL_STUDY] },
            '0020000E': { vr: 'UI', Value: [VOL_SERIES] },
            '00200013': { vr: 'IS', Value: [idx] },
            '00200032': { vr: 'DS', Value: [0, 0, (idx - 1) * 2.5] },
            '00200037': { vr: 'DS', Value: [1, 0, 0, 0, 1, 0] },
            '00280002': { vr: 'US', Value: [1] },
            '00280004': { vr: 'CS', Value: ['MONOCHROME2'] },
            '00280010': { vr: 'US', Value: [64] },
            '00280011': { vr: 'US', Value: [64] },
            '00280030': { vr: 'DS', Value: [1, 1] },
            '00280100': { vr: 'US', Value: [16] },
            '00280101': { vr: 'US', Value: [12] },
            '00280102': { vr: 'US', Value: [11] },
            '00280103': { vr: 'US', Value: [0] },
            '00281050': { vr: 'DS', Value: [-600] },
            '00281051': { vr: 'DS', Value: [1500] },
            '00281052': { vr: 'DS', Value: [-1024] },
            '00281053': { vr: 'DS', Value: [1] },
          })),
        ),
      }),
    );

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    const protocolRegion = page.getByRole('region', { name: 'Hanging Protocol Controls' });
    await expect(protocolRegion).toBeVisible({ timeout: 15_000 });
    await expect(protocolRegion.getByText('Protocol: CT Chest Oncology')).toBeVisible();

    await protocolRegion.getByRole('button', { name: 'Apply Protocol' }).click();
    await expect(protocolRegion.getByText('Applied CT Chest Oncology')).toBeVisible();
    await expect(page.getByRole('complementary', { name: 'Clinical Reports' })).toBeVisible();
    await page.getByRole('complementary', { name: 'Clinical Reports' }).getByRole('button', { name: 'Close' }).click();

    const vrBtn = page.getByRole('button', { name: '3D VR', exact: true });
    await expect(vrBtn).toBeEnabled();
    await vrBtn.click();

    const vrControls = page.getByRole('region', { name: '3D Volume Rendering Controls' });
    await expect(vrControls).toBeVisible();
    await expect(page.getByRole('region', { name: '3D Volume Rendering Viewport' })).toBeVisible();

    await vrControls.getByLabel('VR Transfer Preset').selectOption('CT-Bone');
    await expect(page.getByText(/3D VR · CT Bone \(CT-Bone\)/)).toBeVisible();
    await vrControls.getByRole('button', { name: 'Reset 3D Camera' }).click();

    const vrA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(vrA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0 });
    expect(errors).toEqual([]);
  });

  test('verifies v0.16.0 Live SSE pill, Parquet export, Worklist modal, Cine loop, HU Histogram, De-ID Preview, and Audit filters with Axe WCAG 2.2 AA', async ({
    page,
  }) => {
    const CINE_STUDY = '1.2.826.0.1.3680043.10.5432.4001';
    const CINE_SERIES = '1.2.826.0.1.3680043.10.5432.4001.1';

    await page.route('**/api/stats', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          data_dir: '/tmp/mock',
          embedder: 'local-multimodal-768',
          dimse_move_destinations: ['PACS_ARCHIVE'],
          prefetch_enabled: true,
          prefetch_source_ae: 'PACS_ARCHIVE',
          blob_v2_kind_sample: 'Packed',
          blob_v2_inline_threshold_bytes: 4096,
          available_body_parts: ['CHEST'],
          available_tags: ['qc-v16'],
          auth_enabled: false,
          current_role: 'admin',
          oidc_enabled: false,
          webhooks_configured: 0,
          ups_open_workitems: 1,
          embedding_provenance: {
            active_embedder: 'local-multimodal-768',
            series_by_model: { 'local-multimodal-768': 1 },
            frames_by_model: { 'local-multimodal-768': 3 },
            stale_series_count: 0,
            stale_frames_count: 0,
          },
          series_dataset: {
            exists: true,
            version: 1,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['searchable_text_fts'],
          },
          frames_dataset: {
            exists: true,
            version: 1,
            row_count: 3,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['frames_series_uid_btree'],
          },
        }),
      }),
    );

    await page.route('**/api/search**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          studies: [
            {
              study_instance_uid: CINE_STUDY,
              patient_id: 'PAT-V16-001',
              patient_name: 'Kovacs^Andras',
              accession_number: 'ACC-V16-001',
              study_date: '20261201',
              study_description: 'CT Thorax Cine & Histogram QC',
              modalities: ['CT'],
              max_score: 3.9,
              series: [
                {
                  study_instance_uid: CINE_STUDY,
                  series_instance_uid: CINE_SERIES,
                  patient_id: 'PAT-V16-001',
                  patient_name: 'Kovacs^Andras',
                  accession_number: 'ACC-V16-001',
                  study_date: '20261201',
                  study_description: 'CT Thorax Cine & Histogram QC',
                  modality: 'CT',
                  body_part_examined: 'CHEST',
                  series_number: 1,
                  series_description: 'Thorax Cine Stack 3-slice',
                  instance_count: 3,
                  frame_count: 3,
                  rows: 64,
                  columns: 64,
                  spacing_x_mm: 1,
                  spacing_y_mm: 1,
                  spacing_z_mm: 2.5,
                  window_center_default: -600,
                  window_width_default: 1500,
                  is_volumetric: true,
                  sr_text: '',
                  cohort_tags: ['qc-v16'],
                  thumbnail_url: null,
                  score: 3.9,
                },
              ],
            },
          ],
        }),
      }),
    );

    await page.route(`**/api/studies/${CINE_STUDY}/series/${CINE_SERIES}/frames-manifest`, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          frames: [1, 2, 3].map((idx) => ({
            sop_instance_uid: `${CINE_SERIES}.${idx}`,
            sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
            instance_number: idx,
            frame_number: 1,
            slice_sort_index: idx - 1,
            rows: 64,
            columns: 64,
            window_center: -600,
            window_width: 1500,
            slice_location: (idx - 1) * 2.5,
            ipp_z: (idx - 1) * 2.5,
            transfer_syntax_uid: '1.2.840.10008.1.2.1',
          })),
        }),
      }),
    );

    await page.route(`**/dicomweb/studies/${CINE_STUDY}/series/${CINE_SERIES}/metadata`, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/dicom+json',
        body: JSON.stringify(
          [1, 2, 3].map((idx) => ({
            '00020010': { vr: 'UI', Value: ['1.2.840.10008.1.2.1'] },
            '00080016': { vr: 'UI', Value: ['1.2.840.10008.5.1.4.1.1.2'] },
            '00080018': { vr: 'UI', Value: [`${CINE_SERIES}.${idx}`] },
            '00080060': { vr: 'CS', Value: ['CT'] },
            '0020000D': { vr: 'UI', Value: [CINE_STUDY] },
            '0020000E': { vr: 'UI', Value: [CINE_SERIES] },
            '00200013': { vr: 'IS', Value: [idx] },
            '00200032': { vr: 'DS', Value: [0, 0, (idx - 1) * 2.5] },
            '00200037': { vr: 'DS', Value: [1, 0, 0, 0, 1, 0] },
            '00280002': { vr: 'US', Value: [1] },
            '00280004': { vr: 'CS', Value: ['MONOCHROME2'] },
            '00280010': { vr: 'US', Value: [64] },
            '00280011': { vr: 'US', Value: [64] },
            '00280030': { vr: 'DS', Value: [1, 1] },
            '00280100': { vr: 'US', Value: [16] },
            '00280101': { vr: 'US', Value: [12] },
            '00280102': { vr: 'US', Value: [11] },
            '00280103': { vr: 'US', Value: [0] },
            '00281050': { vr: 'DS', Value: [-600] },
            '00281051': { vr: 'DS', Value: [1500] },
            '00281052': { vr: 'DS', Value: [-1024] },
            '00281053': { vr: 'DS', Value: [1] },
          })),
        ),
      }),
    );

    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    await page.route('**/api/workitems**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          total: 1,
          counts: { SCHEDULED: 1, 'IN PROGRESS': 0, COMPLETED: 0, CANCELED: 0 },
          workitems: [
            {
              workitem_uid: '1.2.826.0.1.3680043.10.5432.999',
              study_instance_uid: CINE_STUDY,
              series_instance_uid: CINE_SERIES,
              patient_name: 'Kovacs^Andras',
              modality: 'CT',
              procedure_step_label: 'AI Nodule Review',
              worklist_label: 'AI_TRIAGE',
              priority: 'HIGH',
              state: 'SCHEDULED',
              transaction_uid: null,
              created_unix_ms: 1_765_000_000_000,
              updated_unix_ms: 1_765_000_000_000,
            },
          ],
        }),
      }),
    );

    await page.route('**/api/inference/models', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          models: [
            {
              id: 'ct-nodule-detector-v1',
              name: 'CT Pulmonary Nodule & Lesion Detector (CPU)',
              kind: 'builtin_cpu',
              modalities: ['CT'],
              description: '3D lesion detector',
              outputs: ['DICOM SEG', 'TID 1500 SR'],
            },
            {
              id: 'radiomics-qc-v1',
              name: '3D Radiomics & Volume QC Profiler (CPU)',
              kind: 'builtin_cpu',
              modalities: ['CT', 'MR'],
              description: 'Volume QC',
              outputs: ['TID 1500 SR'],
            },
          ],
        }),
      }),
    );

    await page.route('**/api/studies/*/series/*/inference', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          model_id: 'ct-nodule-detector-v1',
          study_instance_uid: CINE_STUDY,
          series_instance_uid: CINE_SERIES,
          findings: [
            {
              label: 'AI Candidate Lesion',
              voxel_count: 64,
              volume_mm3: 128.0,
              max_diameter_mm: 8.4,
              mean_value: 42.5,
              std_dev: 6.1,
              centroid_z_mm: 2.5,
              slice_index: 1,
            },
          ],
          summary_text: 'ct-nodule-detector-v1: detected 1 candidate lesion at z = 2.5 mm.',
          execution_ms: 18,
          seg_series_instance_uid: `${CINE_STUDY}.99`,
          sr_series_instance_uid: `${CINE_STUDY}.100`,
          workitem_uid: null,
          workitem_state: null,
        }),
      }),
    );

    const savedGspsStates: Array<Record<string, unknown>> = [];
    await page.route('**/api/studies/*/series/*/presentation-states', async (route) => {
      if (route.request().method() === 'POST') {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        const summary = {
          pr_series_instance_uid: `${CINE_STUDY}.900`,
          pr_sop_instance_uid: `${CINE_STUDY}.900.1`,
          referenced_study_uid: CINE_STUDY,
          referenced_series_uid: CINE_SERIES,
          referenced_sop_instance_uids: [`${CINE_SERIES}.1`],
          label: String(body.label ?? 'CLINICAL_VIEW').toUpperCase(),
          description: String(body.description ?? 'GSPS preset'),
          creator_name: 'Tomo^Viewer',
          creation_date: '20261212',
          window_center: body.window_center ?? -600,
          window_width: body.window_width ?? 1500,
          invert: Boolean(body.invert),
          rotation_deg: Number(body.rotation_deg ?? 0),
          horizontal_flip: Boolean(body.horizontal_flip),
          text_annotations: Array.isArray(body.text_annotations) ? body.text_annotations : [],
        };
        savedGspsStates.push(summary);
        return route.fulfill({
          status: 201,
          contentType: 'application/json',
          body: JSON.stringify({
            pr_series_instance_uid: summary.pr_series_instance_uid,
            pr_sop_instance_uid: summary.pr_sop_instance_uid,
            summary,
            ingested_instances: 1,
          }),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ presentation_states: savedGspsStates }),
      });
    });

    await page.route('**/api/deid/preview', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          profile: 'basic',
          date_strategy: 'generalize_year',
          deidentification_method: 'DICOM PS3.15 Basic Profile',
          total_input_tags: 4,
          removed_count: 1,
          modified_count: 1,
          retained_count: 2,
          entries: [
            { tag: '00100010', action: 'removed', before: 'Doe^Jane', after: null },
            { tag: '00080020', action: 'modified', before: '20260415', after: '20260101' },
            { tag: '00080060', action: 'retained', before: 'CT', after: 'CT' },
          ],
        }),
      }),
    );

    await page.route('**/api/audit**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          enabled: true,
          path: '/data/audit.ndjson',
          chain_valid: true,
          total_entries: 2,
          entries: [
            {
              seq: 1,
              timestamp_unix_ms: 1_765_000_000_000,
              event: 'deid.preview',
              outcome: 'ok',
              actor_role: 'admin',
              actor_fingerprint: 'tok:112233',
              details: { profile: 'basic' },
              prev_hash: '0'.repeat(64),
              entry_hash: 'a'.repeat(64),
            },
            {
              seq: 2,
              timestamp_unix_ms: 1_765_000_005_000,
              event: 'auth.rbac',
              outcome: 'denied',
              actor_role: 'read',
              actor_fingerprint: 'tok:445566',
              details: { route: '/api/deid/preview' },
              prev_hash: 'a'.repeat(64),
              entry_hash: 'b'.repeat(64),
            },
          ],
        }),
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    // 1. Live SSE pill visible in header
    await expect(page.getByText('Live', { exact: true })).toBeVisible({ timeout: 15_000 });

    // 2. Export Cohort modal includes Apache Parquet option
    await page.getByRole('button', { name: 'Export Cohort' }).click();
    const exportDialog = page.getByRole('dialog', {
      name: /Export Lakehouse Cohort \(Time-Travel\)/i,
    });
    await expect(exportDialog).toBeVisible();
    await expect(
      exportDialog.getByRole('radio', { name: /Apache Parquet \(\.parquet/i }),
    ).toBeVisible();
    await expect(
      exportDialog.getByRole('radio', { name: /Apache Arrow IPC \(\.arrow/i }),
    ).toBeVisible();
    await exportDialog.getByRole('button', { name: 'Cancel' }).click();

    // 3. Worklist modal opens and passes Axe WCAG 2.2 AA
    await page.getByRole('button', { name: /Worklist \(1\)/i }).click();
    const worklistDialog = page.getByRole('dialog', { name: /DICOMweb UPS-RS/i });
    await expect(worklistDialog).toBeVisible();
    await expect(worklistDialog.getByText(/AI Nodule Review/)).toBeVisible();
    const worklistA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(worklistA11y.violations).toEqual([]);
    await worklistDialog.getByRole('button', { name: 'Close' }).click();

    // 4. Multi-slice Cine Loop controls + Histogram drawer
    const playBtn = page.getByRole('button', { name: 'Play Cine' });
    await expect(playBtn).toBeVisible({ timeout: 15_000 });
    await page.getByLabel('Cine frame rate').selectOption('16');
    await page.getByRole('button', { name: 'Loop', exact: true }).click();
    await expect(page.getByRole('button', { name: 'Boomerang', exact: true })).toBeVisible();
    await playBtn.click();
    await expect(page.getByRole('button', { name: 'Pause Cine' })).toBeVisible();
    await page.getByRole('button', { name: 'Pause Cine' }).click();

    const histBtn = page.getByRole('button', { name: 'Histogram', exact: true });
    await histBtn.click();
    const histPanel = page.getByRole('complementary', { name: 'Intensity Histogram' });
    await expect(histPanel).toBeVisible();
    const histA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(histA11y.violations).toEqual([]);
    await histPanel.getByRole('button', { name: 'Close' }).click();

    // 5. De-ID Preview Admin modal + diff table + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'De-ID Preview' }).click();
    const deidDialog = page.getByRole('dialog', { name: 'De-Identification Policy Preview' });
    await expect(deidDialog).toBeVisible();
    await deidDialog.getByRole('button', { name: 'Run Preview' }).click();
    await expect(deidDialog.getByText('Removed: 1')).toBeVisible();
    await expect(deidDialog.getByText('00100010')).toBeVisible();
    const deidA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(deidA11y.violations).toEqual([]);
    await deidDialog.getByRole('button', { name: 'Close' }).click();

    // 6. Audit Log filter bar + CSV export + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'Audit Log' }).click();
    const auditDialog = page.getByRole('dialog', { name: 'Security Audit Log' });
    await expect(auditDialog).toBeVisible();
    await expect(auditDialog.getByText('deid.preview')).toBeVisible();
    await expect(auditDialog.getByText('auth.rbac')).toBeVisible();
    await auditDialog.getByLabel('Filter audit outcome').selectOption('denied');
    await expect(auditDialog.getByText('Showing 1 of 2 loaded rows')).toBeVisible();
    await expect(auditDialog.getByText('auth.rbac')).toBeVisible();
    await expect(auditDialog.getByRole('button', { name: 'Export CSV' })).toBeEnabled();
    const auditA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(auditA11y.violations).toEqual([]);
    await auditDialog.getByRole('button', { name: 'Close' }).click();

    // 7. Interactive AI Inference Runner modal + findings table + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'Run AI', exact: true }).click();
    const inferenceDialog = page.getByRole('dialog', {
      name: 'Interactive AI Inference Runner',
    });
    await expect(inferenceDialog).toBeVisible();
    await inferenceDialog.getByRole('button', { name: 'Execute AI Model' }).click();
    await expect(inferenceDialog.getByRole('rowheader', { name: 'AI Candidate Lesion' })).toBeVisible();
    await expect(inferenceDialog.getByText(/SEG:/)).toBeVisible();
    await expect(inferenceDialog.getByText(/SR:/)).toBeVisible();
    const inferenceA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(inferenceA11y.violations).toEqual([]);
    await inferenceDialog.getByRole('button', { name: 'Close' }).click();

    // 8. DICOM GSPS Presentation States drawer + overlay note + Axe WCAG 2.2 AA
    await page.getByRole('button', { name: /^GSPS/i }).click();
    const gspsPanel = page.getByRole('complementary', { name: 'GSPS Presentation States' });
    await expect(gspsPanel).toBeVisible();
    await gspsPanel.locator('#gsps-label-input').fill('NODULE_QA');
    await gspsPanel.locator('#gsps-note-input').fill('RUL apical focus');
    await gspsPanel.getByLabel('Invert Grayscale LUT (INVERSE)').check();
    await gspsPanel.locator('#gsps-rotation-select').selectOption('90');
    await gspsPanel.getByRole('button', { name: 'Save GSPS' }).click();
    await expect(gspsPanel.getByText(/Saved GSPS "NODULE_QA"/i)).toBeVisible();
    await expect(gspsPanel.getByRole('button', { name: 'Applied' })).toBeVisible();
    await expect(page.getByLabel('GSPS text annotations')).toContainText('RUL apical focus');
    const gspsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(gspsA11y.violations).toEqual([]);
    await gspsPanel.getByRole('button', { name: 'Close' }).click();

    // 9. Saved SQL Queries in SQL Explorer + Cohort Analytics SVG modal + Axe WCAG 2.2 AA
    const savedSqlRows: Array<Record<string, unknown>> = [];
    await page.route('**/api/sql/saved**', async (route) => {
      if (route.request().method() === 'POST') {
        const body = route.request().postDataJSON() as { name: string; sql: string };
        const entry = {
          id: 'sql_e2e_1',
          name: body.name,
          description: '',
          sql: body.sql,
          created_at_unix_secs: 1_765_540_000,
          updated_at_unix_secs: 1_765_540_000,
        };
        savedSqlRows.unshift(entry);
        return route.fulfill({
          status: 201,
          contentType: 'application/json',
          body: JSON.stringify(entry),
        });
      }
      if (route.request().method() === 'DELETE') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ deleted: savedSqlRows[0] ?? {} }),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ queries: savedSqlRows }),
      });
    });

    await page.getByRole('button', { name: 'SQL Explorer', exact: true }).click();
    const sqlDialog = page.getByRole('dialog', { name: 'Lakehouse SQL Explorer' });
    await expect(sqlDialog).toBeVisible();
    await sqlDialog.locator('#saved-sql-name').fill('E2E Saved CT Query');
    await sqlDialog.getByRole('button', { name: 'Save Query' }).click();
    await expect(sqlDialog.getByText(/Saved "E2E Saved CT Query"/i)).toBeVisible();
    await expect(sqlDialog.getByText('E2E Saved CT Query', { exact: true })).toBeVisible();
    const savedSqlA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(savedSqlA11y.violations).toEqual([]);
    await sqlDialog.getByRole('button', { name: 'Close' }).click();

    await page.getByRole('button', { name: 'Analytics', exact: true }).click();
    const analyticsDialog = page.getByRole('dialog', { name: 'Cohort Lakehouse Analytics' });
    await expect(analyticsDialog).toBeVisible();
    await expect(analyticsDialog.getByRole('img', { name: /Series by modality/i })).toBeVisible();
    await expect(analyticsDialog.getByRole('rowheader', { name: 'CT' })).toBeVisible();
    const analyticsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(analyticsA11y.violations).toEqual([]);
    await analyticsDialog.getByRole('button', { name: 'Filter CT (1)' }).click();
    await expect(analyticsDialog).not.toBeVisible();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('verifies Fetch Priors modal (dry-run C-FIND and live C-MOVE) with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const prefetchRequests: Array<Record<string, unknown>> = [];
    await page.route('**/api/studies/*/prefetch', async (route) => {
      const body = (route.request().postDataJSON() ?? {}) as Record<string, unknown>;
      prefetchRequests.push(body);
      const dryRun = Boolean(body.dry_run);
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          current_study_uid: '1.2.826.0.1.3680043.10.5432.1001',
          source_ae: String(body.source_ae ?? 'PACS_ARCHIVE'),
          move_destination_ae: String(body.move_destination_ae ?? 'TOMO'),
          dry_run: dryRun,
          candidates_found: 2,
          selected_prior_uids: ['1.2.826.0.1.3680043.10.5432.0900'],
          already_local_uids: [],
          moved_priors: dryRun
            ? []
            : [
                {
                  study_instance_uid: '1.2.826.0.1.3680043.10.5432.0900',
                  status_hex: '0x0000',
                  completed: 12,
                  failed: 0,
                  warning: 0,
                  succeeded: true,
                },
              ],
          total_completed_subops: dryRun ? 0 : 12,
          total_failed_subops: 0,
        }),
      });
    });

    const errors = collectErrors(page);
    await page.goto('/');

    await page
      .getByRole('button', { name: /Fetch priors for/i })
      .first()
      .click();
    const prefetchDialog = page.getByRole('dialog', {
      name: /Fetch Prior Studies/i,
    });
    await expect(prefetchDialog).toBeVisible();
    await prefetchDialog.locator('#prefetch-max-priors').fill('2');
    await prefetchDialog.getByRole('button', { name: 'Preview Priors' }).click();
    await expect(prefetchDialog.getByText('Dry-run C-FIND')).toBeVisible();
    await expect(
      prefetchDialog.getByText('1.2.826.0.1.3680043.10.5432.0900'),
    ).toBeVisible();
    await prefetchDialog.getByLabel('Dry run (C-FIND preview only)').uncheck();
    await prefetchDialog.getByRole('button', { name: 'Fetch Priors' }).click();
    await expect(prefetchDialog.getByText('Live C-MOVE')).toBeVisible();
    await expect(prefetchDialog.getByText(/Moved \(12 ok, 0 fail, 0x0000\)/i)).toBeVisible();
    expect(prefetchRequests).toHaveLength(2);
    expect(prefetchRequests[0]).toMatchObject({
      source_ae: 'PACS_ARCHIVE',
      max_priors: 2,
      dry_run: true,
    });
    expect(prefetchRequests[1]).toMatchObject({
      source_ae: 'PACS_ARCHIVE',
      max_priors: 2,
      dry_run: false,
    });
    const prefetchA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(prefetchA11y.violations).toEqual([]);
    await prefetchDialog.getByRole('button', { name: 'Close' }).click();
    await expect(prefetchDialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('verifies 1-click Compare Prior longitudinal 2-Up Compare with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    const LONG_CURR_STUDY = '1.2.826.0.1.3680043.10.5432.6002';
    const LONG_CURR_SERIES = '1.2.826.0.1.3680043.10.5432.6002.1';
    const LONG_PRIOR_STUDY = '1.2.826.0.1.3680043.10.5432.6001';
    const LONG_PRIOR_SERIES = '1.2.826.0.1.3680043.10.5432.6001.1';
    const OTHER_STUDY = '1.2.826.0.1.3680043.10.5432.7001';
    const OTHER_SERIES = '1.2.826.0.1.3680043.10.5432.7001.1';

    await page.route('**/api/search**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          studies: [
            {
              study_instance_uid: LONG_CURR_STUDY,
              patient_id: 'PAT-LONG-1',
              patient_name: 'Longitudinal^Maya',
              accession_number: 'ACC-L2',
              study_date: '20260615',
              study_description: 'Chest CT Follow-up',
              modalities: ['CT'],
              max_score: 0.99,
              series: [
                {
                  study_instance_uid: LONG_CURR_STUDY,
                  series_instance_uid: LONG_CURR_SERIES,
                  patient_id: 'PAT-LONG-1',
                  patient_name: 'Longitudinal^Maya',
                  accession_number: 'ACC-L2',
                  study_date: '20260615',
                  study_description: 'Chest CT Follow-up',
                  modality: 'CT',
                  body_part_examined: 'CHEST',
                  series_number: 1,
                  series_description: 'Follow-up Lung Window',
                  instance_count: 1,
                  frame_count: 1,
                  rows: 64,
                  columns: 64,
                  spacing_x_mm: 1.25,
                  spacing_y_mm: 1.25,
                  spacing_z_mm: 2.5,
                  window_center_default: -600,
                  window_width_default: 1500,
                  is_volumetric: false,
                  sr_text: '',
                  cohort_tags: [],
                  thumbnail_url: `/api/series/${LONG_CURR_STUDY}/${LONG_CURR_SERIES}/thumbnail`,
                  score: 0.99,
                },
              ],
            },
            {
              study_instance_uid: LONG_PRIOR_STUDY,
              patient_id: 'PAT-LONG-1',
              patient_name: 'Longitudinal^Maya',
              accession_number: 'ACC-L1',
              study_date: '20251215',
              study_description: 'Chest CT Baseline',
              modalities: ['CT'],
              max_score: 0.9,
              series: [
                {
                  study_instance_uid: LONG_PRIOR_STUDY,
                  series_instance_uid: LONG_PRIOR_SERIES,
                  patient_id: 'PAT-LONG-1',
                  patient_name: 'Longitudinal^Maya',
                  accession_number: 'ACC-L1',
                  study_date: '20251215',
                  study_description: 'Chest CT Baseline',
                  modality: 'CT',
                  body_part_examined: 'CHEST',
                  series_number: 1,
                  series_description: 'Baseline Lung Window',
                  instance_count: 1,
                  frame_count: 1,
                  rows: 64,
                  columns: 64,
                  spacing_x_mm: 1.25,
                  spacing_y_mm: 1.25,
                  spacing_z_mm: 2.5,
                  window_center_default: -600,
                  window_width_default: 1500,
                  is_volumetric: false,
                  sr_text: '',
                  cohort_tags: [],
                  thumbnail_url: `/api/series/${LONG_PRIOR_STUDY}/${LONG_PRIOR_SERIES}/thumbnail`,
                  score: 0.9,
                },
              ],
            },
            {
              study_instance_uid: OTHER_STUDY,
              patient_id: 'OTHER-PAT',
              patient_name: 'Control^Alex',
              accession_number: 'ACC-O1',
              study_date: '20260110',
              study_description: 'Head CT',
              modalities: ['CT'],
              max_score: 0.7,
              series: [
                {
                  study_instance_uid: OTHER_STUDY,
                  series_instance_uid: OTHER_SERIES,
                  patient_id: 'OTHER-PAT',
                  patient_name: 'Control^Alex',
                  accession_number: 'ACC-O1',
                  study_date: '20260110',
                  study_description: 'Head CT',
                  modality: 'CT',
                  body_part_examined: 'HEAD',
                  series_number: 1,
                  series_description: 'Brain 5mm',
                  instance_count: 1,
                  frame_count: 1,
                  rows: 64,
                  columns: 64,
                  spacing_x_mm: 1.25,
                  spacing_y_mm: 1.25,
                  spacing_z_mm: 5.0,
                  window_center_default: 40,
                  window_width_default: 80,
                  is_volumetric: false,
                  sr_text: '',
                  cohort_tags: [],
                  thumbnail_url: `/api/series/${OTHER_STUDY}/${OTHER_SERIES}/thumbnail`,
                  score: 0.7,
                },
              ],
            },
          ],
        }),
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    const comparePriorBtn = page.getByRole('button', {
      name: /Compare Prior for Longitudinal\^Maya \(2025-12-15 \(-182d\)\)/i,
    });
    await expect(comparePriorBtn).toBeVisible();
    await comparePriorBtn.click();

    await expect(
      page.getByRole('button', { name: /Compare Prior \(2025-12-15 \(-182d\)\)/i }),
    ).toHaveAttribute('aria-pressed', 'true');
    await expect(page.getByRole('button', { name: 'Sync Scroll' })).toHaveAttribute(
      'aria-pressed',
      'true',
    );
    await expect(page.getByRole('button', { name: 'Sync W/L' })).toHaveAttribute(
      'aria-pressed',
      'true',
    );
    await expect(page.getByText('Current 2026-06-15 vs Prior 2025-12-15 (-182d)')).toBeVisible();
    await expect(page.getByText(/Current \(2026-06-15\):/)).toBeVisible();
    await expect(page.getByText(/Prior \(2025-12-15 \(-182d\)\):/)).toBeVisible();

    const comparePriorA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(comparePriorA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('displays DIMSE TLS & Prefetch telemetry pills and exports Secondary Capture (SC) with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    await page.route('**/api/stats', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          data_dir: '/tmp/mock',
          embedder: 'local-multimodal-768',
          dimse_enabled: true,
          dimse_ae_title: 'TOMO',
          dimse_port: 11112,
          dimse_tls_enabled: true,
          dimse_outbound_tls_enabled: true,
          dimse_move_destinations: ['PACS_ARCHIVE'],
          prefetch_enabled: true,
          prefetch_source_ae: 'PACS_ARCHIVE',
          blob_v2_kind_sample: 'Packed',
          blob_v2_inline_threshold_bytes: 4096,
          available_body_parts: ['CHEST'],
          available_tags: ['baseline'],
          series_dataset: {
            exists: true,
            version: 2,
            row_count: 2,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['searchable_text_fts'],
          },
          frames_dataset: {
            exists: true,
            version: 2,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['frames_series_uid_btree'],
          },
        }),
      }),
    );

    const scRequests: Array<Record<string, unknown>> = [];
    await page.route('**/api/studies/*/series/*/secondary-capture', async (route) => {
      const body = (route.request().postDataJSON() ?? {}) as Record<string, unknown>;
      scRequests.push(body);
      return route.fulfill({
        status: 201,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          referenced_series_uid: CT_SERIES_UID,
          sc_series_instance_uid: '2.25.99887766',
          sc_sop_instance_uid: '2.25.11223344',
          rows: 512,
          columns: 512,
          ingested_instances: 1,
        }),
      });
    });

    const errors = collectErrors(page);
    await page.goto('/');

    await expect(page.getByText('DIMSE TLS :11112', { exact: true })).toBeVisible();
    await expect(page.getByText('Prefetch: PACS_ARCHIVE', { exact: true })).toBeVisible();

    const saveScButton = page.getByRole('button', { name: 'Save SC', exact: true });
    await expect(saveScButton).toBeEnabled();
    await saveScButton.click();

    const scDialog = page.getByRole('dialog', {
      name: /Create DICOM Secondary Capture/i,
    });
    await expect(scDialog).toBeVisible();
    await scDialog.locator('#sc-series-desc').fill('E2E Key Snapshot');
    await scDialog.locator('#sc-banner-text').fill('RUL NODULE');
    await scDialog.getByLabel('Draw ROI bounding box overlay').check();
    await scDialog.locator('#sc-box-label').fill('NODULE');
    await scDialog.getByRole('button', { name: 'Create Secondary Capture' }).click();

    await expect(scDialog.getByText('2.25.99887766')).toBeVisible();
    await expect(scDialog.getByText(/512×512 RGB/i)).toBeVisible();
    expect(scRequests).toHaveLength(1);
    expect(scRequests[0]).toMatchObject({
      frame_index: 0,
      series_description: 'E2E Key Snapshot',
      banner_text: 'RUL NODULE',
      boxes: [{ x: 16, y: 16, width: 48, height: 48, label: 'NODULE' }],
    });

    const scA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(scA11y.violations).toEqual([]);

    await scDialog.getByRole('button', { name: 'Close' }).click();
    await expect(scDialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('surfaces acquisition metadata in sidebar, search facets, Header inspector, and Cohort Analytics with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    const acqStudy = {
      study_instance_uid: STUDY_UID,
      patient_id: 'PAT-ONC-001',
      patient_name: 'Rivera^Elena',
      accession_number: 'ACC-CT-2026-0142',
      study_date: '20261115',
      study_description: 'CT Chest w/ Contrast',
      modalities: ['CT'],
      max_score: null,
      series: [
        {
          study_instance_uid: STUDY_UID,
          series_instance_uid: CT_SERIES_UID,
          patient_id: 'PAT-ONC-001',
          patient_name: 'Rivera^Elena',
          accession_number: 'ACC-CT-2026-0142',
          study_date: '20261115',
          study_description: 'CT Chest w/ Contrast',
          modality: 'CT',
          body_part_examined: 'CHEST',
          series_number: 1,
          series_description: 'Axial Lung 2.5mm',
          instance_count: 1,
          frame_count: 1,
          rows: 64,
          columns: 64,
          spacing_x_mm: 1,
          spacing_y_mm: 1,
          spacing_z_mm: 2.5,
          window_center_default: -600,
          window_width_default: 1500,
          is_volumetric: true,
          sr_text: '',
          cohort_tags: ['baseline'],
          thumbnail_url: null,
          score: null,
          institution_name: 'Tomo Clinical Research Hospital',
          station_name: 'CT-THORAX-01',
          device_serial_number: 'SN-FORCE-9042',
          manufacturer: 'Siemens Healthineers',
          manufacturer_model_name: 'SOMATOM Force',
          scanner_software_version: 'syngo CT VB20A',
          protocol_name: 'CHEST_LOWDOSE_CONTRAST',
          convolution_kernel: 'Br40f',
          reconstruction_method: 'ADMIRE',
          slice_thickness_mm: 2.5,
          ctdi_vol: 6.4,
        },
      ],
    };

    const searchUrls: string[] = [];
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    await page.route('**/api/stats', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          data_dir: '/tmp/mock',
          embedder: 'local-multimodal-768',
          blob_v2_kind_sample: 'Packed',
          blob_v2_inline_threshold_bytes: 4096,
          available_body_parts: ['CHEST'],
          available_tags: ['baseline'],
          available_manufacturers: ['Siemens Healthineers'],
          available_institutions: ['Tomo Clinical Research Hospital'],
          available_protocols: ['CHEST_LOWDOSE_CONTRAST'],
          available_kernels: ['Br40f'],
          series_dataset: {
            exists: true,
            version: 2,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['searchable_text_fts'],
          },
          frames_dataset: {
            exists: true,
            version: 2,
            row_count: 1,
            fragment_count: 1,
            storage_version: '2.2',
            indexes: ['frames_series_uid_btree'],
          },
        }),
      }),
    );

    await page.route('**/api/search*', (route) => {
      searchUrls.push(route.request().url());
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({ mode: 'hybrid', studies: [acqStudy] }),
      });
    });

    await page.route(`**/dicomweb/studies/${STUDY_UID}/series/${CT_SERIES_UID}/instances/*/metadata`, (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/dicom+json',
        body: JSON.stringify([
          {
            '00080070': { vr: 'LO', Value: ['Siemens Healthineers'] },
            '00181210': { vr: 'SH', Value: ['Br40f'] },
          },
        ]),
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    // 1. Sidebar series acquisition subtitle
    await expect(
      page.getByText('Siemens Healthineers SOMATOM Force · Br40f · 2.5 mm · 6.4 mGy'),
    ).toBeVisible();

    // 2. Expand facet filters, fill Manufacturer + Max CTDIvol, verify query params
    await page.getByText('Acquisition, Date & Body Part Filters').click();
    await page.locator('#facet-manufacturer').fill('Siemens Healthineers');
    await page.locator('#facet-max-ctdi').fill('10');
    await page.getByRole('button', { name: 'Apply Filters' }).click();

    await expect
      .poll(() =>
        searchUrls.some(
          (u) =>
            u.includes('manufacturer=Siemens+Healthineers') && u.includes('max_ctdi_vol=10'),
        ),
      )
      .toBe(true);

    // 3. Open Header inspector and verify Acquisition Specifications <dl>
    await page.getByRole('button', { name: 'Header', exact: true }).click();
    const acqSection = page.getByRole('region', { name: 'Acquisition Specifications' });
    await expect(acqSection).toBeVisible();
    await expect(acqSection.getByText('Siemens Healthineers SOMATOM Force')).toBeVisible();
    await expect(acqSection.getByText('Br40f')).toBeVisible();
    await expect(acqSection.getByText('6.4 mGy')).toBeVisible();
    await page.getByRole('button', { name: 'Close', exact: true }).click();

    // 4. Open Cohort Analytics modal, verify KPIs, chart, responsive table, and Axe WCAG 2.2 AA
    await page.getByRole('button', { name: 'Analytics', exact: true }).click();
    const analyticsDialog = page.getByRole('dialog', { name: /Cohort Lakehouse Analytics/i });
    await expect(analyticsDialog).toBeVisible();
    await expect(analyticsDialog.getByText('Median Slice')).toBeVisible();
    await expect(analyticsDialog.getByText('2.5 mm')).toBeVisible();
    await expect(analyticsDialog.getByText('Median CTDIvol')).toBeVisible();
    await expect(analyticsDialog.getByText('6.4 mGy')).toBeVisible();
    await expect(
      analyticsDialog.getByRole('heading', { name: 'Series by Manufacturer' }),
    ).toBeVisible();
    await expect(
      analyticsDialog.getByRole('region', {
        name: /Acquisition Parameters by Scanner & Protocol/i,
      }),
    ).toBeVisible();

    const acqA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(acqA11y.violations).toEqual([]);

    // 5. Click 1-click manufacturer pivot button closes dialog and searches with manufacturer
    await analyticsDialog
      .getByRole('button', { name: 'Filter Siemens Healthineers (1)' })
      .click();
    await expect(analyticsDialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('opens Gateway & Spool Observability modal showing live spool, peers, and telemetry with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    let gatewayFetches = 0;
    let spoolFlushed = false;
    const peersList: Array<{
      ae_title: string;
      protocol: string;
      endpoint: string;
      tls_enabled: boolean;
      supports_prefetch: boolean;
      source: string;
      removable: boolean;
    }> = [
      {
        ae_title: 'PACS_ARCHIVE',
        protocol: 'dimse_tls',
        endpoint: 'tls://10.0.0.10:2762',
        tls_enabled: true,
        supports_prefetch: true,
        source: 'config',
        removable: false,
      },
      {
        ae_title: 'CLOUD_STOW',
        protocol: 'stow_rs_tls',
        endpoint: 'https://lakehouse.example.org/dicomweb/studies',
        tls_enabled: true,
        supports_prefetch: false,
        source: 'config',
        removable: false,
      },
    ];
    await page.route('**/api/events*', (route) =>
      route.fulfill({
        status: 200,
        headers: {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache',
        },
        body: 'event: connected\ndata: {"ok":true}\n\n',
      }),
    );

    await page.route('**/api/gateway/peers', (route) => {
      if (route.request().method() === 'POST') {
        const created = {
          ae_title: 'AI_ROUTER',
          protocol: 'stow_rs_tls',
          endpoint: 'https://ai.example.org/dicomweb/studies',
          tls_enabled: true,
          supports_prefetch: false,
          source: 'runtime',
          removable: true,
        };
        peersList.push(created);
        return route.fulfill({
          status: 201,
          contentType: 'application/json',
          body: JSON.stringify(created),
        });
      }
      return route.continue();
    });

    await page.route('**/api/gateway/peers/AI_ROUTER', (route) => {
      if (route.request().method() === 'DELETE') {
        const idx = peersList.findIndex((p) => p.ae_title === 'AI_ROUTER');
        if (idx >= 0) peersList.splice(idx, 1);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ deleted: true, ae_title: 'AI_ROUTER' }),
        });
      }
      return route.continue();
    });

    await page.route('**/api/gateway/peers/PACS_ARCHIVE/test', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          ae_title: 'PACS_ARCHIVE',
          protocol: 'dimse_tls',
          endpoint: 'tls://10.0.0.10:2762',
          tls_enabled: true,
          ok: true,
          latency_ms: 14,
          dimse_status: 0,
          detail: 'C-ECHO success (0x0000)',
        }),
      }),
    );

    await page.route('**/api/gateway/spool/flush', (route) => {
      spoolFlushed = true;
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          flushed_studies: 1,
          total_sops: 24,
          assembled: [
            {
              study_uid_sha256: 'abcdef0123456789deadbeef00001111',
              ingest_mode: 'both',
              sop_count: 24,
              series_count: 1,
              modalities: ['CT'],
              calling_aes: ['CT_SCANNER_01'],
              receive_count: 1,
              is_duplicate_resend: false,
              lance_series_ingested: 1,
              lance_frames_ingested: 24,
              assembled_at_micros: 1730000001000000,
            },
          ],
        }),
      });
    });

    await page.route('**/api/gateway/calling-aes', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          static_calling_aes: [],
          runtime_calling_aes: ['CT_SCANNER_01', 'MR_SCANNER_02'],
          allowed_calling_aes: ['CT_SCANNER_01', 'MR_SCANNER_02'],
          enforced: true,
        }),
      }),
    );

    await page.route('**/api/gateway/peers/*/policy', (route) => {
      if (route.request().method() === 'DELETE') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ deleted: true, ae_title: 'PACS_ARCHIVE' }),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          ae_title: 'PACS_ARCHIVE',
          configured: true,
          policy: {
            target_transfer_syntax: '1.2.840.10008.1.2.5',
            tag_overrides: { '00080080': 'ARCHIVE HOSP' },
            strip_tags: ['00081010'],
            strip_private_tags: true,
          },
        }),
      });
    });

    await page.route('**/api/gateway/outbound/status', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          enabled: true,
          queue_dir: '/data/outbound',
          pending: 0,
          retrying: 0,
          delivered: 2,
          dead_letter: 1,
          recent_jobs: [
            {
              job_id: 'job-dead-001',
              study_uid_sha256: 'deadbeef1234567890abcdef',
              destination_ae: 'PACS_ARCHIVE',
              destination_endpoint: '10.0.0.5:104',
              transport: 'dimse_c_store',
              state: 'dead_letter',
              attempts: 5,
              max_attempts: 5,
              instance_count: 12,
              payload_bytes: 2048,
              next_attempt_at_ms: 0,
              created_at_ms: 1730000000000,
              updated_at_ms: 1730000005000,
              last_error: 'connection refused',
            },
          ],
        }),
      }),
    );

    await page.route('**/api/gateway/outbound/*/retry', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          job_id: 'job-dead-001',
          study_uid_sha256: 'deadbeef1234567890abcdef',
          destination_ae: 'PACS_ARCHIVE',
          destination_endpoint: '10.0.0.5:104',
          transport: 'dimse_c_store',
          state: 'pending',
          attempts: 0,
          max_attempts: 5,
          instance_count: 12,
          payload_bytes: 2048,
          next_attempt_at_ms: 0,
          created_at_ms: 1730000000000,
          updated_at_ms: 1730000006000,
        }),
      }),
    );

    await page.route('**/api/gateway/mwl/query', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          source_ae: 'PACS_ARCHIVE',
          count: 1,
          items: [
            {
              patient_id: 'MWL-PAT-1',
              accession_number: 'ACC-MWL-1',
              modality: 'CT',
              scheduled_start_date: '20261230',
              scheduled_start_time: '093000',
              scheduled_station_ae: 'CT_01',
              requested_procedure_description: 'Chest CT w/ Contrast',
            },
          ],
        }),
      }),
    );

    await page.route('**/api/gateway/status', (route) => {
      gatewayFetches += 1;
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          dimse_enabled: true,
          dimse_ae_title: 'TOMO_GW',
          dimse_port: 11112,
          dimse_strict_ae: true,
          dimse_tls_enabled: true,
          dimse_mtls_enabled: true,
          dimse_outbound_tls_enabled: true,
          dimse_allowed_calling_aes: ['CT_SCANNER_01'],
          ingest_mode: 'both',
          prefetch_enabled: true,
          prefetch_source_ae: 'PACS_ARCHIVE',
          prefetch_move_destination_ae: 'TOMO_GW',
          prefetch_max_priors: 3,
          prefetch_lookback_days: 365,
          prefetch_match_modality: true,
          prefetch_match_body_part: true,
          peers: peersList,
          spool: {
            enabled: true,
            ingest_mode: 'both',
            spool_dir: '/data/spool',
            grace_ms: 500,
            idle_debounce_ms: 5000,
            max_study_wait_ms: 60000,
            inflight_bytes: spoolFlushed ? 0 : 13107200,
            max_inflight_bytes: 536870912,
            inflight_utilization_pct: spoolFlushed ? 0 : 2.4,
            inflight_studies_count: spoolFlushed ? 0 : 1,
            inflight_studies: spoolFlushed
              ? []
              : [
                  {
                    study_uid_sha256: 'abcdef0123456789deadbeef00001111',
                    sop_count: 24,
                    active_associations: 1,
                    age_ms: 1200,
                    idle_ms: 80,
                    released: false,
                    calling_aes: ['CT_SCANNER_01'],
                  },
                ],
            assembled_history_entries: spoolFlushed ? 5 : 4,
            max_history_entries: 10000,
            recent_assemblies: [
              {
                study_uid_sha256: '99887766554433221100aabbccddeeff',
                ingest_mode: 'both',
                sop_count: 64,
                series_count: 2,
                modalities: ['CT', 'SR'],
                calling_aes: ['CT_SCANNER_01'],
                receive_count: 1,
                is_duplicate_resend: false,
                lance_series_ingested: 2,
                lance_frames_ingested: 64,
                assembled_at_micros: 1730000000000000,
              },
            ],
          },
          telemetry: {
            dimse_associations_active: 1,
            dimse_associations_accepted: 12,
            dimse_associations_rejected: 2,
            study_routes_total: 5,
            stow_pushes_total: 3,
            prefetch_runs_total: 4,
            prefetch_priors_moved_total: 7,
          },
        }),
      });
    });

    const errors = collectErrors(page);
    await page.goto('/');

    await page.getByRole('button', { name: 'Gateway', exact: true }).click();
    const gwDialog = page.getByRole('dialog', { name: /Gateway & Spool Observability/i });
    await expect(gwDialog).toBeVisible();

    await expect(gwDialog.getByText('DIMSE mTLS :11112')).toBeVisible();
    await expect(gwDialog.getByText('12.5 MiB / 512.0 MiB')).toBeVisible();
    await expect(gwDialog.getByRole('rowheader', { name: 'PACS_ARCHIVE' })).toBeVisible();
    await expect(gwDialog.getByText('DIMSE TLS', { exact: true })).toBeVisible();
    await expect(gwDialog.getByRole('rowheader', { name: 'CLOUD_STOW' })).toBeVisible();
    await expect(gwDialog.getByText('STOW-RS TLS', { exact: true })).toBeVisible();
    await expect(gwDialog.getByText('abcdef0123456789')).toBeVisible();
    await expect(gwDialog.getByText('9988776655443322')).toBeVisible();

    await gwDialog.getByRole('button', { name: 'Refresh' }).click();
    await expect.poll(() => gatewayFetches).toBeGreaterThanOrEqual(2);

    // Live peer C-ECHO probe action + WCAG 2.2 AA check with badge visible
    await gwDialog.getByRole('button', { name: 'Test peer PACS_ARCHIVE' }).click();
    await expect(gwDialog.getByText('Pass · 14ms')).toBeVisible();

    // Runtime peer registration + removal + Axe WCAG 2.2 AA check
    await gwDialog.locator('#gateway-peer-ae').fill('AI_ROUTER');
    await gwDialog
      .locator('#gateway-peer-endpoint')
      .fill('stows://ai.example.org/dicomweb/studies');
    await gwDialog.getByRole('button', { name: 'Add Peer' }).click();
    await expect(gwDialog.getByText('AI_ROUTER', { exact: true })).toBeVisible();
    await expect(gwDialog.getByRole('button', { name: 'Remove peer AI_ROUTER' })).toBeVisible();

    // Calling-AE allowlist, peer egress policy editor, outbound queue retry & MWL query
    await gwDialog.locator('#gateway-calling-aes').fill('CT_SCANNER_01, MR_SCANNER_02');
    await gwDialog.getByRole('button', { name: 'Save Calling AEs' }).click();
    await expect(gwDialog.getByText(/Updated calling-AE allowlist/i)).toBeVisible();

    await gwDialog.getByRole('button', { name: 'Edit policy for PACS_ARCHIVE' }).click();
    await expect(gwDialog.getByText('Egress Policy: PACS_ARCHIVE')).toBeVisible();
    await gwDialog.getByRole('button', { name: 'Save Policy' }).click();
    await expect(gwDialog.getByText('Saved egress policy for PACS_ARCHIVE.')).toBeVisible();

    await expect(gwDialog.getByText('dead_letter')).toBeVisible();
    await gwDialog.getByRole('button', { name: 'Retry outbound job job-dead-001' }).click();
    await expect(gwDialog.getByText('Queued retry for outbound job job-dead-001.')).toBeVisible();

    await gwDialog.locator('#gateway-mwl-modality').fill('CT');
    await gwDialog.getByRole('button', { name: 'Query MWL' }).click();
    await expect(gwDialog.getByText('ACC-MWL-1')).toBeVisible();

    const gwA11yProbe = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(gwA11yProbe.violations).toEqual([]);

    await gwDialog.getByRole('button', { name: 'Remove peer AI_ROUTER' }).click();
    await expect(gwDialog.getByText('Removed peer AI_ROUTER.')).toBeVisible();
    await expect(gwDialog.getByRole('button', { name: 'Remove peer AI_ROUTER' })).toBeHidden();

    // Admin Flush All action + WCAG 2.2 AA check after inflight table clears
    await gwDialog.getByRole('button', { name: 'Flush All' }).click();
    await expect(gwDialog.getByText('Flushed 1 study (24 SOPs).')).toBeVisible();
    await expect(gwDialog.getByText('abcdef0123456789')).toBeHidden();

    const gwA11yFlushed = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(gwA11yFlushed.violations).toEqual([]);

    await gwDialog.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(gwDialog).toBeHidden();

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });

  test('renders RTSTRUCT contours, Encapsulated PDF docs, Key Object Selections, and lazy-loaded WSI pyramid viewer with Axe WCAG 2.2 AA and Zero Browser Storage', async ({
    page,
  }) => {
    const DOC_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.4';
    const DOC_SOP_UID = `${DOC_SERIES_UID}.1`;
    const SM_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.5';
    const SM_L0_SOP_UID = `${SM_SERIES_UID}.1`;
    const SM_L1_SOP_UID = `${SM_SERIES_UID}.2`;
    const RT_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.6';
    const RT_SOP_UID = `${RT_SERIES_UID}.1`;
    const KOS_SERIES_UID = '1.2.826.0.1.3680043.10.5432.1001.7';
    const KOS_SOP_UID = `${KOS_SERIES_UID}.1`;

    const docSummary = {
      study_instance_uid: STUDY_UID,
      series_instance_uid: DOC_SERIES_UID,
      sop_instance_uid: DOC_SOP_UID,
      document_title: 'Pathology Report',
      mime_type: 'application/pdf',
      byte_length: 2048,
      content_date: '20261115',
      series_description: 'Pathology Report',
      referenced_series_uids: [CT_SERIES_UID],
    };

    const kosList: Array<{
      study_instance_uid: string;
      kos_series_instance_uid: string;
      kos_sop_instance_uid: string;
      series_description: string;
      content_date: string;
      content_time: string;
      title: { code_value: string; coding_scheme_designator: string; code_meaning: string };
      description: string;
      retrieve_ae_title?: string;
      referenced_series_uids: string[];
      referenced_objects: Array<{
        study_instance_uid: string;
        series_instance_uid: string;
        sop_instance_uid: string;
        sop_class_uid: string;
        frame_numbers: number[];
      }>;
    }> = [
      {
        study_instance_uid: STUDY_UID,
        kos_series_instance_uid: KOS_SERIES_UID,
        kos_sop_instance_uid: KOS_SOP_UID,
        series_description: 'KOS: Manifest',
        content_date: '20261115',
        content_time: '120000',
        title: {
          code_value: '113030',
          coding_scheme_designator: 'DCM',
          code_meaning: 'Manifest',
        },
        description: 'IHE XDS-I.b study manifest',
        retrieve_ae_title: 'TOMO_PACS',
        referenced_series_uids: [CT_SERIES_UID],
        referenced_objects: [
          {
            study_instance_uid: STUDY_UID,
            series_instance_uid: CT_SERIES_UID,
            sop_instance_uid: SOP_UID,
            sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
            frame_numbers: [1],
          },
        ],
      },
    ];

    const extendedStudy = {
      ...MOCK_STUDIES[0],
      modalities: ['CT', 'SR', 'DOC', 'SM'],
      series: [
        ...MOCK_STUDIES[0].series,
        {
          study_instance_uid: STUDY_UID,
          series_instance_uid: DOC_SERIES_UID,
          patient_id: 'PAT-ONC-001',
          patient_name: 'Rivera^Elena',
          accession_number: 'ACC-CT-2026-0142',
          study_date: '20261115',
          study_description: 'CT Chest w/ Contrast - Pulmonary Nodule Surveillance',
          modality: 'DOC',
          body_part_examined: 'CHEST',
          series_number: 3,
          series_description: 'Pathology Report',
          instance_count: 1,
          frame_count: 0,
          rows: 0,
          columns: 0,
          spacing_x_mm: 1,
          spacing_y_mm: 1,
          spacing_z_mm: 1,
          window_center_default: 40,
          window_width_default: 400,
          is_volumetric: false,
          sr_text: JSON.stringify(docSummary),
          cohort_tags: [],
          thumbnail_url: null,
          score: 3.5,
        },
        {
          study_instance_uid: STUDY_UID,
          series_instance_uid: SM_SERIES_UID,
          patient_id: 'PAT-ONC-001',
          patient_name: 'Rivera^Elena',
          accession_number: 'ACC-CT-2026-0142',
          study_date: '20261115',
          study_description: 'CT Chest w/ Contrast - Pulmonary Nodule Surveillance',
          modality: 'SM',
          body_part_examined: 'LUNG',
          series_number: 4,
          series_description: 'H&E Biopsy Slide',
          instance_count: 2,
          frame_count: 5,
          rows: 512,
          columns: 512,
          spacing_x_mm: 0.0005,
          spacing_y_mm: 0.0005,
          spacing_z_mm: 1,
          window_center_default: 128,
          window_width_default: 256,
          is_volumetric: false,
          sr_text: '',
          cohort_tags: [],
          thumbnail_url: null,
          score: 3.4,
        },
      ],
    };

    await page.route('**/api/search*', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          query: '',
          modality: 'ALL',
          mode: 'hybrid',
          study_count: 1,
          studies: [extendedStudy],
        }),
      }),
    );

    await page.route('**/api/studies/**/rtstructs', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          referenced_series_instance_uid: CT_SERIES_UID,
          rtstructs: [
            {
              rt_series_instance_uid: RT_SERIES_UID,
              rt_sop_instance_uid: RT_SOP_UID,
              referenced_study_uid: STUDY_UID,
              referenced_series_uids: [CT_SERIES_UID],
              structure_set_label: 'CHEST_PLAN',
              structure_set_name: 'Thoracic RT Plan',
              structure_set_date: '20261115',
              rois: [
                {
                  roi_number: 1,
                  roi_name: 'PTV_LUNG',
                  roi_description: 'Primary target volume',
                  roi_interpreted_type: 'PTV',
                  display_color_rgb: [255, 64, 64],
                  contour_count: 1,
                  point_count: 3,
                  contours: [
                    {
                      referenced_sop_instance_uid: SOP_UID,
                      geometric_type: 'CLOSED_PLANAR',
                      z_mm: 0,
                      points: [
                        [-10, -10, 0],
                        [10, -10, 0],
                        [0, 10, 0],
                      ],
                    },
                  ],
                },
              ],
            },
          ],
        }),
      }),
    );

    await page.route('**/api/studies/**/documents', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          documents: [docSummary],
        }),
      }),
    );

    await page.route('**/api/studies/**/instances/**/pdf', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/pdf',
        body: Buffer.from('%PDF-1.4\n%%EOF\n', 'utf8'),
      }),
    );

    await page.route('**/api/studies/**/key-objects', async (route) => {
      if (route.request().method() === 'POST') {
        const body = route.request().postDataJSON() as {
          title_code?: string;
          description?: string;
        };
        const created = {
          study_instance_uid: STUDY_UID,
          kos_series_instance_uid: `${KOS_SERIES_UID}.2`,
          kos_sop_instance_uid: `${KOS_SOP_UID}.2`,
          series_description: 'KOS: For Teaching',
          content_date: '20261115',
          content_time: '120500',
          title: {
            code_value: body.title_code ?? '113004',
            coding_scheme_designator: 'DCM',
            code_meaning: 'For Teaching',
          },
          description: body.description ?? '',
          referenced_series_uids: [CT_SERIES_UID],
          referenced_objects: [
            {
              study_instance_uid: STUDY_UID,
              series_instance_uid: CT_SERIES_UID,
              sop_instance_uid: SOP_UID,
              sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
              frame_numbers: [1],
            },
          ],
        };
        kosList.push(created);
        return route.fulfill({
          status: 201,
          contentType: 'application/json',
          body: JSON.stringify({
            kos_series_instance_uid: created.kos_series_instance_uid,
            kos_sop_instance_uid: created.kos_sop_instance_uid,
            summary: created,
            ingested_instances: 1,
          }),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          key_objects: kosList,
        }),
      });
    });

    await page.route('**/api/studies/**/wsi/pyramid', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'application/json',
        body: JSON.stringify({
          study_instance_uid: STUDY_UID,
          series_instance_uid: SM_SERIES_UID,
          base_width: 512,
          base_height: 512,
          levels: [
            {
              level_index: 0,
              sop_instance_uid: SM_L0_SOP_UID,
              image_type: 'ORIGINAL\\PRIMARY\\VOLUME\\NONE',
              total_width: 512,
              total_height: 512,
              tile_width: 256,
              tile_height: 256,
              tiles_x: 2,
              tiles_y: 2,
              frame_count: 4,
              downsample: 1,
              dimension_organization_type: 'TILED_FULL',
            },
            {
              level_index: 1,
              sop_instance_uid: SM_L1_SOP_UID,
              image_type: 'DERIVED\\PRIMARY\\VOLUME\\RESAMPLED',
              total_width: 256,
              total_height: 256,
              tile_width: 256,
              tile_height: 256,
              tiles_x: 1,
              tiles_y: 1,
              frame_count: 1,
              downsample: 2,
              dimension_organization_type: 'TILED_FULL',
            },
          ],
          ancillary_images: [],
        }),
      }),
    );

    await page.route('**/api/studies/**/wsi/tiles/**', (route) =>
      route.fulfill({
        status: 200,
        contentType: 'image/png',
        body: TINY_PNG,
      }),
    );

    const errors = collectErrors(page);
    await page.goto('/');

    // Wait for companion clinical metadata badges to populate on CT series
    await expect(page.getByRole('button', { name: 'RTSTRUCT (1)' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Docs (1)' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Key Objects (1)' })).toBeVisible();

    // 1. RTSTRUCT drawer + SVG contour overlay + visibility toggle + WCAG 2.2 AA
    await page.getByRole('button', { name: 'RTSTRUCT (1)' }).click();
    const rtDrawer = page.getByRole('complementary', { name: 'RT Structure Sets' });
    await expect(rtDrawer).toBeVisible();
    await expect(rtDrawer.getByText(/CHEST_PLAN/)).toBeVisible();
    await expect(rtDrawer.getByText('PTV_LUNG', { exact: true })).toBeVisible();
    const rtSvg = page.locator('svg[aria-label="RTSTRUCT contour overlays"]');
    await expect(rtSvg.locator('polygon')).toHaveCount(1);

    const rtA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(rtA11y.violations).toEqual([]);

    const ptvCheckbox = rtDrawer.getByRole('checkbox', { name: /PTV_LUNG/ });
    await ptvCheckbox.uncheck();
    await expect(rtSvg).toBeHidden();
    await ptvCheckbox.check();
    await expect(rtSvg).toBeVisible();

    // 2. Key Object Selection drawer + create new teaching KOS + WCAG 2.2 AA
    await page.getByRole('button', { name: 'Key Objects (1)' }).click();
    const kosDrawer = page.getByRole('complementary', { name: 'Key Object Selections' });
    await expect(kosDrawer).toBeVisible();
    await expect(kosDrawer.getByText('113030 · Manifest')).toBeVisible();
    await expect(kosDrawer.getByText(/AE: TOMO_PACS/)).toBeVisible();

    await kosDrawer.locator('#kos-title-select').selectOption('113004');
    await kosDrawer.locator('#kos-desc-input').fill('RUL nodule teaching slice');
    await kosDrawer.getByRole('button', { name: 'Flag Key Frame' }).click();
    await expect(kosDrawer.getByText('Created KOS "For Teaching".')).toBeVisible();
    await expect(page.getByRole('button', { name: 'Key Objects (2)' })).toBeVisible();

    const kosA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(kosA11y.violations).toEqual([]);

    // 3. Encapsulated PDF drawer + inline PDF viewer card + WCAG 2.2 AA
    await page.getByRole('button', { name: 'Docs (1)' }).click();
    const docsDrawer = page.getByRole('complementary', { name: 'Encapsulated PDF Documents' });
    await expect(docsDrawer).toBeVisible();
    await expect(docsDrawer.getByText('Pathology Report')).toBeVisible();

    const docsA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(docsA11y.violations).toEqual([]);

    await docsDrawer.getByRole('button', { name: 'View' }).click();
    const pdfCard = page.locator('section[aria-label="Encapsulated PDF Document"]');
    await expect(pdfCard).toBeVisible();
    await expect(pdfCard.locator('iframe[title="Pathology Report"]')).toBeVisible();

    // 4. Lazy-loaded Whole-Slide Imaging (SM) pyramid viewer + WCAG 2.2 AA
    await page.getByRole('button', { name: /\[SM\] H&E Biopsy Slide/ }).click();
    const wsiViewer = page.locator('section[aria-label="Whole-Slide Imaging Pyramid Viewer"]');
    await expect(wsiViewer).toBeVisible();
    await expect(wsiViewer.getByText('512×512 px · 2 level(s)')).toBeVisible();
    await expect(wsiViewer.locator('img[alt="WSI tile L1 (0,0)"]')).toBeVisible();

    await wsiViewer.getByRole('button', { name: /L0 \(1\/1×\)/ }).click();
    await expect(wsiViewer.locator('img[alt="WSI tile L0 (0,0)"]')).toBeVisible();
    await wsiViewer.getByRole('button', { name: 'Zoom in' }).click();
    await expect(wsiViewer.getByText('140%')).toBeVisible();
    await wsiViewer.getByRole('button', { name: 'Reset' }).click();
    await expect(wsiViewer.getByText('100%')).toBeVisible();

    const wsiA11y = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .options({ rules: { 'target-size': { enabled: true } } })
      .analyze();
    expect(wsiA11y.violations).toEqual([]);

    const storageCounts = await page.evaluate(() => ({
      local: window.localStorage.length,
      session: window.sessionStorage.length,
      cookies: document.cookie,
    }));
    expect(storageCounts).toEqual({ local: 0, session: 0, cookies: '' });
    expect(errors).toEqual([]);
  });
});
