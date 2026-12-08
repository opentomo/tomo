// @vitest-environment node
import { describe, expect, test } from 'vitest';
import * as hegel from '@hegeldev/hegel';
import * as gs from '@hegeldev/hegel/generators';
import {
  buildSearchUrl,
  buildWadoImageId,
  buildWadoRsSeriesMetadataUrl,
  buildWadoUriInstanceUrl,
  computeVoiRange,
  type FrameDescriptor,
} from '../api/client';
import { clampSlabThicknessMm, MAX_MPR_SLAB_THICKNESS_MM, MIN_MPR_SLAB_THICKNESS_MM } from '../cornerstone/mprProjection';
import { mapSeriesFramesToMetadata } from '../cornerstone/seriesMapping';
import {
  extractMeasurementBadges,
  findNearestSliceIndexForZ,
  parseSrReportSections,
} from '../cornerstone/srReport';
import { resolveWorkstationShortcut } from '../cornerstone/workstationShortcuts';
import {
  compositeSegMasksRgba,
  extractMultipartFirstPart,
  resliceSegVolumesToCanvasRgba,
  type SegSegmentVolume,
} from '../cornerstone/segOverlay';
import { wrapDicomInMultipartRelated } from '../cornerstone/measurements';
import { buildSqlCsvContent, formatSqlCellValue } from '../api/sqlPresets';
import { getApplicableProtocols, matchHangingProtocol } from '../cornerstone/hangingProtocols';
import {
  getDefaultVolume3dPreset,
  getVolume3dPresetsForModality,
} from '../cornerstone/volume3d';
import { nextCineSliceIndex } from '../cornerstone/cine';
import { computeIntensityHistogram } from '../cornerstone/histogram';

const uidGen = gs.fromRegex('1\\.2\\.[0-9]{1,6}(\\.[0-9]{1,6}){1,5}');

describe('Hegel PBT — frontend helpers & Cornerstone frame mapping', () => {
  test('computeVoiRange always produces finite ordered bounds without NaN propagation', () => {
    hegel.test((tc) => {
      const wc = tc.draw(gs.floats({ minValue: -10_000, maxValue: 10_000 }));
      const ww = tc.draw(gs.floats({ minValue: -10_000, maxValue: 50_000 }));
      const range = computeVoiRange(wc, ww);

      expect(Number.isFinite(range.lower)).toBe(true);
      expect(Number.isFinite(range.upper)).toBe(true);
      expect(range.lower).toBeLessThan(range.upper);
      const expectedWidth = Math.max(ww, 1);
      expect(range.upper - range.lower).toBeCloseTo(expectedWidth, 6);
      expect((range.lower + range.upper) / 2).toBeCloseTo(wc, 6);
    });

    hegel.test((tc) => {
      const special = gs.sampledFrom([NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, 0, -500, 1500]);
      const wc = tc.draw(special);
      const ww = tc.draw(special);
      const range = computeVoiRange(wc, ww);

      expect(Number.isFinite(range.lower)).toBe(true);
      expect(Number.isFinite(range.upper)).toBe(true);
      expect(range.lower).toBeLessThan(range.upper);
    });
  });

  test('buildSearchUrl round-trips queries cleanly through URLSearchParams', () => {
    hegel.test((tc) => {
      const query = tc.draw(gs.text({ maxSize: 80 }));
      const modality = tc.draw(
        gs.oneOf(
          gs.sampledFrom(['ALL', 'CT', 'MR', 'SR', '']),
          gs.fromRegex('[A-Z]{2,4}'),
        ),
      );
      const mode = tc.draw(gs.sampledFrom(['hybrid', 'bm25', 'vector'] as const));

      const urlStr = buildSearchUrl(query, modality, mode);
      expect(urlStr.startsWith('/api/search')).toBe(true);
      const parsed = new URL(urlStr, 'http://localhost');
      expect(parsed.pathname).toBe('/api/search');

      const trimmed = query.trim();
      expect(parsed.searchParams.get('q')).toBe(trimmed || null);

      if (modality && modality !== 'ALL') {
        expect(parsed.searchParams.get('modality')).toBe(modality);
      } else {
        expect(parsed.searchParams.get('modality')).toBeNull();
      }

      expect(parsed.searchParams.get('mode')).toBe(mode === 'hybrid' ? null : mode);
    });
  });

  test('buildWadoImageId strips arbitrary trailing slashes and preserves DICOM UIDs', () => {
    hegel.test((tc) => {
      const host = tc.draw(gs.sampledFrom(['http://127.0.0.1:8090', 'https://dicom.example.org']));
      const slashes = tc.draw(gs.integers({ minValue: 0, maxValue: 5 }));
      const origin = `${host}${'/'.repeat(slashes)}`;
      const studyUid = tc.draw(uidGen);
      const seriesUid = tc.draw(uidGen);
      const sopUid = tc.draw(uidGen);
      const frame = tc.draw(gs.integers({ minValue: 1, maxValue: 10_000 }));

      const imageId = buildWadoImageId(origin, studyUid, seriesUid, sopUid, frame);
      expect(imageId).toBe(
        `wadors:${host}/dicomweb/studies/${studyUid}/series/${seriesUid}/instances/${sopUid}/frames/${frame}`,
      );
      expect(imageId.replace('wadors:', '').includes('//dicomweb')).toBe(false);
    });
  });

  test('mapSeriesFramesToMetadata preserves frame order and associates multi-frame SOP metadata', () => {
    hegel.test((tc) => {
      const studyUid = tc.draw(uidGen);
      const seriesUid = tc.draw(uidGen);
      const nSops = tc.draw(gs.integers({ minValue: 1, maxValue: 5 }));
      const sops = Array.from({ length: nSops }, (_, i) => `${seriesUid}.${i + 1}`);

      const includeMetaMask = sops.map(() => tc.draw(gs.booleans()));
      const metadataList: Record<string, unknown>[] = [];
      const metaMap = new Map<string, Record<string, unknown>>();
      for (let i = 0; i < sops.length; i++) {
        if (includeMetaMask[i]) {
          const item = {
            '00080018': { vr: 'UI', Value: [sops[i]] },
            sliceMarker: i,
          };
          metadataList.push(item);
          metaMap.set(sops[i], item);
        }
      }

      const frames: FrameDescriptor[] = [];
      let sortIdx = 0;
      for (const sop of sops) {
        const frameCount = tc.draw(gs.integers({ minValue: 1, maxValue: 3 }));
        for (let f = 1; f <= frameCount; f++) {
          frames.push({
            sop_instance_uid: sop,
            sop_class_uid: '1.2.840.10008.5.1.4.1.1.2',
            instance_number: sortIdx + 1,
            frame_number: f,
            slice_sort_index: sortIdx,
            rows: 192,
            columns: 192,
            window_center: -600,
            window_width: 1500,
            slice_location: sortIdx * 2.5,
            ipp_z: sortIdx * 2.5,
            transfer_syntax_uid: '1.2.840.10008.1.2.1',
          });
          sortIdx++;
        }
      }

      const shuffledFrames = tc.draw(gs.permutations(frames));
      const mapped = mapSeriesFramesToMetadata(
        'http://127.0.0.1:8090/',
        studyUid,
        seriesUid,
        metadataList,
        shuffledFrames,
      );

      expect(mapped).toHaveLength(shuffledFrames.length);
      for (let i = 0; i < shuffledFrames.length; i++) {
        const frame = shuffledFrames[i];
        expect(mapped[i].imageId).toBe(
          `wadors:http://127.0.0.1:8090/dicomweb/studies/${studyUid}/series/${seriesUid}/instances/${frame.sop_instance_uid}/frames/${frame.frame_number}`,
        );
        const expectedMeta = metaMap.get(frame.sop_instance_uid) ?? metadataList[0];
        expect(mapped[i].metadata).toBe(expectedMeta);
      }
    });
  });

  test('compositeSegMasksRgba and extractMultipartFirstPart maintain invariants over arbitrary inputs', () => {
    hegel.test((tc) => {
      const rows = tc.draw(gs.integers({ minValue: 1, maxValue: 12 }));
      const cols = tc.draw(gs.integers({ minValue: 1, maxValue: 12 }));
      const n = rows * cols;
      const mask = new Uint8Array(
        tc.draw(gs.arrays(gs.integers({ minValue: 0, maxValue: 255 }), { minSize: n, maxSize: n })),
      );
      const r = tc.draw(gs.integers({ minValue: 0, maxValue: 255 }));
      const g = tc.draw(gs.integers({ minValue: 0, maxValue: 255 }));
      const b = tc.draw(gs.integers({ minValue: 0, maxValue: 255 }));
      const a = tc.draw(gs.integers({ minValue: 0, maxValue: 255 }));

      const out = compositeSegMasksRgba(rows, cols, [{ mask, colorRgba: [r, g, b, a] }]);
      expect(out).toHaveLength(n * 4);
      for (let i = 0; i < n; i++) {
        if (mask[i] === 0 || a === 0) {
          expect(out[i * 4 + 3]).toBe(0);
        } else {
          expect(out[i * 4]).toBe(r);
          expect(out[i * 4 + 1]).toBe(g);
          expect(out[i * 4 + 2]).toBe(b);
        }
      }

      const bnd = tc.draw(gs.fromRegex('bnd-[a-z0-9]{3,10}'));
      const prefix = new TextEncoder().encode(`--${bnd}\r\nContent-Type: application/octet-stream\r\n\r\n`);
      const suffix = new TextEncoder().encode(`\r\n--${bnd}--\r\n`);
      const joined = new Uint8Array(prefix.length + mask.length + suffix.length);
      joined.set(prefix, 0);
      joined.set(mask, prefix.length);
      joined.set(suffix, prefix.length + mask.length);
      expect(extractMultipartFirstPart(`multipart/related; boundary="${bnd}"`, joined)).toEqual(mask);
    });
  });

  test('monotonic opacity and hidden segment suppression across arbitrary 3D SEG reslice planes', () => {
    hegel.test((tc) => {
      const width = tc.draw(gs.integers({ minValue: 4, maxValue: 24 }));
      const height = tc.draw(gs.integers({ minValue: 4, maxValue: 24 }));
      const lowOpacity = tc.draw(
        gs.floats({ minValue: 0.1, maxValue: 0.45, allowNan: false, allowInfinity: false }),
      );
      const highOpacity = tc.draw(
        gs.floats({ minValue: 0.55, maxValue: 1.0, allowNan: false, allowInfinity: false }),
      );

      const numSlices = 4;
      const rows = 4;
      const cols = 4;
      const data = new Uint8Array(numSlices * rows * cols).fill(1);
      const volume: SegSegmentVolume = {
        segmentNumber: 1,
        segmentLabel: 'Solid Core',
        colorRgba: [239, 68, 68, 128],
        dims: [cols, rows, numSlices],
        data,
        bbox: [0, 0, 0, cols - 1, rows - 1, numSlices - 1],
        centroidIjk: [1.5, 1.5, 1.5],
      };

      const lowRes = resliceSegVolumesToCanvasRgba(
        width,
        height,
        [volume],
        {},
        lowOpacity,
        [0, 0, 1],
        [cols - 1, 0, 1],
        [0, rows - 1, 1],
      );
      const highRes = resliceSegVolumesToCanvasRgba(
        width,
        height,
        [volume],
        {},
        highOpacity,
        [0, 0, 1],
        [cols - 1, 0, 1],
        [0, rows - 1, 1],
      );
      expect(lowRes).not.toBeNull();
      expect(highRes).not.toBeNull();
      expect(lowRes!.rgba[3]).toBeGreaterThan(0);
      expect(lowRes!.rgba[3]).toBeLessThanOrEqual(highRes!.rgba[3]);

      const hiddenRes = resliceSegVolumesToCanvasRgba(
        width,
        height,
        [volume],
        { 1: true },
        highOpacity,
        [0, 0, 1],
        [cols - 1, 0, 1],
        [0, rows - 1, 1],
      );
      expect(hiddenRes).toBeNull();
    });
  });

  test('round-trips arbitrary DICOM payload bytes through STOW-RS multipart/related wrapping', () => {
    hegel.test((tc) => {
      const bnd = tc.draw(gs.fromRegex('stow-[A-Za-z0-9]{4,12}'));
      const arr = tc.draw(
        gs.arrays(gs.integers({ minValue: 0, maxValue: 255 }), { minSize: 8, maxSize: 256 }),
      );
      const payload = Uint8Array.from(arr);
      const wrapped = wrapDicomInMultipartRelated(payload, bnd);
      const unpacked = extractMultipartFirstPart(
        `multipart/related; type="application/dicom"; boundary="${bnd}"`,
        wrapped,
      );
      expect(unpacked).toEqual(payload);
    });
  });

  test('parses arbitrary SR strings without panicking and finds minimal |ipp_z - target| slice', () => {
    hegel.test((tc) => {
      const txt = tc.draw(gs.text({ maxSize: 120 }));
      const parsed = parseSrReportSections(txt);
      expect(Array.isArray(parsed)).toBe(true);
      if (txt.trim().length > 0) {
        expect(parsed.length).toBeGreaterThan(0);
      }

      const zVals = tc.draw(
        gs.arrays(gs.floats({ minValue: -500, maxValue: 500, allowNan: false, allowInfinity: false }), {
          minSize: 1,
          maxSize: 32,
        }),
      );
      const target = tc.draw(
        gs.floats({ minValue: -500, maxValue: 500, allowNan: false, allowInfinity: false }),
      );
      const frames = zVals.map((ipp_z) => ({ ipp_z }));
      const idx = findNearestSliceIndexForZ(frames, target);
      expect(idx).not.toBeNull();
      const bestDist = Math.abs(frames[idx!].ipp_z - target);
      for (const f of frames) {
        expect(bestDist).toBeLessThanOrEqual(Math.abs(f.ipp_z - target) + 1e-9);
      }

      const key = tc.draw(
        gs.sampledFrom(['[', ']', 'j', 'k', '1', '2', 'r', 'm', 's', 'h', '?', 'Escape'] as const),
      );
      expect(
        resolveWorkstationShortcut(
          key,
          { ctrlKey: true },
          {
            viewMode: 'stack',
            isVolumetric: true,
            hasSegmentations: true,
            hasOpenDrawer: true,
            presetCount: 5,
          },
        ),
      ).toBeNull();
    });
  });

  test('buildSqlCsvContent preserves headers, escapes quotes/commas, and formats scalars safely', () => {
    hegel.test((tc) => {
      const colNames = ['modality', 'desc,note', 'frames'];
      const mod = tc.draw(gs.sampledFrom(['CT', 'MR', 'SEG', 'SR']));
      const note = tc.draw(
        gs.sampledFrom([null, 'plain', 'comma,val', 'quote"val', 'line1\nline2'] as const),
      );
      const count = tc.draw(gs.integers({ minValue: 0, maxValue: 5000 }));
      const csv = buildSqlCsvContent(
        colNames.map((name) => ({ name })),
        [[mod, note, count]],
      );
      expect(csv.endsWith('\n')).toBe(true);
      expect(csv.startsWith('modality,"desc,note",frames\n')).toBe(true);
      if (note === 'quote"val') {
        expect(csv).toContain('"quote""val"');
      }
      expect(formatSqlCellValue(note)).toBe(note === null ? 'NULL' : note);
    });
  });

  test('clampSlabThicknessMm, extractMeasurementBadges, and WADO URL builders preserve invariants', () => {
    hegel.test((tc) => {
      const rawMm = tc.draw(gs.floats({ minValue: -100, maxValue: 500, allowNan: false, allowInfinity: false }));
      const clamped = clampSlabThicknessMm(rawMm);
      expect(Number.isInteger(clamped)).toBe(true);
      expect(clamped).toBeGreaterThanOrEqual(MIN_MPR_SLAB_THICKNESS_MM);
      expect(clamped).toBeLessThanOrEqual(MAX_MPR_SLAB_THICKNESS_MM);

      const study = tc.draw(uidGen);
      const series = tc.draw(uidGen);
      const sop = tc.draw(uidGen);
      const frame = tc.draw(gs.integers({ minValue: 1, maxValue: 200 }));
      const wadoRs = buildWadoRsSeriesMetadataUrl('https://pacs.example.org///', study, series);
      expect(wadoRs).toBe(`https://pacs.example.org/dicomweb/studies/${study}/series/${series}/metadata`);
      const wadoUri = buildWadoUriInstanceUrl('https://pacs.example.org///', study, series, sop, {
        frameNumber: frame,
      });
      const parsed = new URL(wadoUri);
      expect(parsed.pathname).toBe('/wado');
      expect(parsed.searchParams.get('requestType')).toBe('WADO');
      expect(parsed.searchParams.get('studyUID')).toBe(study);
      expect(parsed.searchParams.get('seriesUID')).toBe(series);
      expect(parsed.searchParams.get('objectUID')).toBe(sop);
      expect(parsed.searchParams.get('frameNumber')).toBe(String(frame));

      const mmVal = tc.draw(gs.integers({ minValue: 1, maxValue: 99 }));
      const huVal = tc.draw(gs.integers({ minValue: -1000, maxValue: 2000 }));
      const badges = extractMeasurementBadges(
        `Nodule ${mmVal}.5 mm (${huVal} HU) at z = -12.0 mm`,
      );
      expect(badges).toContain(`${mmVal}.5 mm`);
      expect(badges).toContain(`${huVal} HU`);
    });
  });

  test('Hanging Protocols and 3D VR presets preserve applicability invariants', () => {
    hegel.test((tc) => {
      const modality = tc.draw(gs.sampledFrom(['CT', 'MR', 'OT', 'US']));
      const bodyPart = tc.draw(gs.sampledFrom(['CHEST', 'BRAIN', 'ABDOMEN', 'BONE', '']));
      const isVolumetric = tc.draw(gs.booleans());

      const series = {
        study_instance_uid: '1.2.826.0.1.1',
        series_instance_uid: '1.2.826.0.1.1.1',
        patient_id: 'PAT-PBT',
        patient_name: 'Hegel^Test',
        accession_number: 'ACC-PBT',
        study_date: '20261115',
        study_description: `${modality} ${bodyPart}`,
        modality,
        body_part_examined: bodyPart,
        series_number: 1,
        series_description: `${modality} ${bodyPart}`,
        instance_count: isVolumetric ? 16 : 1,
        frame_count: isVolumetric ? 16 : 1,
        rows: 64,
        columns: 64,
        spacing_x_mm: 1,
        spacing_y_mm: 1,
        spacing_z_mm: 2.5,
        window_center_default: 40,
        window_width_default: 400,
        is_volumetric: isVolumetric,
        sr_text: '',
        thumbnail_url: null,
        score: null,
      };

      const matched = matchHangingProtocol(series);
      const applicable = getApplicableProtocols(series);
      expect(applicable.length).toBeGreaterThanOrEqual(1);
      expect(applicable.some((p) => p.id === matched.id)).toBe(true);
      if (!isVolumetric) {
        expect(applicable.every((p) => !p.requiresVolumetric)).toBe(true);
      }

      const vrList = getVolume3dPresetsForModality(modality);
      expect(vrList.length).toBeGreaterThanOrEqual(3);
      const defPreset = getDefaultVolume3dPreset(modality, bodyPart);
      expect(vrList.some((p) => p.id === defPreset)).toBe(true);
    });
  });

  test('nextCineSliceIndex and computeIntensityHistogram satisfy structural and statistical invariants', () => {
    hegel.test((tc) => {
      const total = tc.draw(gs.integers({ minValue: 1, maxValue: 64 }));
      const current = tc.draw(gs.integers({ minValue: -5, maxValue: total + 5 }));
      const mode = tc.draw(gs.sampledFrom(['loop', 'boomerang'] as const));
      const dir = tc.draw(gs.sampledFrom([1, -1] as const));

      const next = nextCineSliceIndex(current, total, mode, dir);
      expect(Number.isInteger(next.index)).toBe(true);
      expect(next.index).toBeGreaterThanOrEqual(0);
      expect(next.index).toBeLessThan(total);
      if (total <= 1) {
        expect(next.index).toBe(0);
        expect(next.direction).toBe(1);
      } else if (mode === 'loop') {
        expect(next.direction).toBe(1);
        const clamped = Math.min(total - 1, Math.max(0, current));
        expect(next.index).toBe((clamped + 1) % total);
      }
    });

    hegel.test((tc) => {
      const binCount = tc.draw(gs.integers({ minValue: 4, maxValue: 64 }));
      const vals = tc.draw(
        gs.arrays(gs.integers({ minValue: -1024, maxValue: 3071 }), { minSize: 1, maxSize: 256 }),
      );
      const hist = computeIntensityHistogram(vals, {
        binCount,
        modality: 'CT',
      });
      expect(hist).not.toBeNull();
      const res = hist!;
      expect(res.unit).toBe('HU');
      expect(res.bins).toHaveLength(binCount);
      expect(res.bins.reduce((acc, b) => acc + b.count, 0)).toBe(res.sampleCount);
      expect(res.min).toBeLessThanOrEqual(res.p5);
      expect(res.p5).toBeLessThanOrEqual(res.p95);
      expect(res.p95).toBeLessThanOrEqual(res.max);
      expect(res.min).toBeLessThanOrEqual(res.mean);
      expect(res.mean).toBeLessThanOrEqual(res.max);
      expect(res.stdDev).toBeGreaterThanOrEqual(0);
      expect(res.bins.every((b) => b.normalizedHeight >= 0 && b.normalizedHeight <= 1)).toBe(true);
      expect(res.bins.some((b) => b.normalizedHeight === 1)).toBe(true);
    });
  });
});
