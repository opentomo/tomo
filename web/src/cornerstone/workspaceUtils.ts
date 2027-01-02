import { Enums } from '@cornerstonejs/core';
import {
  BidirectionalTool,
  CrosshairsTool,
  EllipticalROITool,
  Enums as ToolEnums,
  LengthTool,
  PanTool,
  ToolGroupManager,
  WindowLevelTool,
  ZoomTool,
} from '@cornerstonejs/tools';
import type {
  EncapsulatedPdfSummary,
  FrameDescriptor,
  GspsSummary,
  KosSummary,
  RtStructSummary,
  SegmentationMetadata,
} from '../api/client';
import type { ToolMode } from './init';
import type { MprProjectionMode } from './mprProjection';

export function resolveCornerstoneBlendMode(mode: MprProjectionMode): Enums.BlendModes {
  switch (mode) {
    case 'composite':
      return Enums.BlendModes.COMPOSITE;
    case 'mip':
      return Enums.BlendModes.MAXIMUM_INTENSITY_BLEND;
    case 'minip':
      return Enums.BlendModes.MINIMUM_INTENSITY_BLEND;
    case 'average':
      return Enums.BlendModes.AVERAGE_INTENSITY_BLEND;
  }
}

export type ViewMode = 'stack' | 'mpr' | 'vr' | 'compare';

export const COHORT_TAG_PATTERN = /^[a-z0-9][a-z0-9._-]{0,47}$/;

export const TOOL_NAME_BY_MODE: Record<ToolMode, string> = {
  WindowLevel: WindowLevelTool.toolName,
  Pan: PanTool.toolName,
  Zoom: ZoomTool.toolName,
  Length: LengthTool.toolName,
  Bidirectional: BidirectionalTool.toolName,
  EllipticalROI: EllipticalROITool.toolName,
  Crosshairs: CrosshairsTool.toolName,
};

export const ALL_PRIMARY_TOOLS: ToolMode[] = [
  'WindowLevel',
  'Pan',
  'Zoom',
  'Length',
  'Bidirectional',
  'EllipticalROI',
  'Crosshairs',
];

export function applyActiveTool(toolGroupId: string, active: ToolMode, mode: ViewMode): void {
  const tg = ToolGroupManager.getToolGroup(toolGroupId);
  if (!tg || mode === 'vr') return;

  for (const key of ALL_PRIMARY_TOOLS) {
    if (key === 'Crosshairs' && mode !== 'mpr') continue;
    const name = TOOL_NAME_BY_MODE[key];
    if (key === active) {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Primary }],
      });
    } else if (key === 'Zoom') {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Secondary }],
      });
    } else if (key === 'Pan') {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Auxiliary }],
      });
    } else {
      tg.setToolPassive(name);
    }
  }
}

export const EMPTY_FRAMES: FrameDescriptor[] = [];
export const EMPTY_SEGMENTATIONS: SegmentationMetadata[] = [];
export const EMPTY_PRESENTATION_STATES: GspsSummary[] = [];
export const EMPTY_RTSTRUCTS: RtStructSummary[] = [];
export const EMPTY_DOCUMENTS: EncapsulatedPdfSummary[] = [];
export const EMPTY_KEY_OBJECTS: KosSummary[] = [];

export interface SliceGeometry {
  ipp: [number, number, number];
  iop: [number, number, number, number, number, number];
  rowSpacingMm: number;
  colSpacingMm: number;
  rows: number;
  cols: number;
}

function readNumArray(meta: Record<string, unknown>, tag: string): number[] | null {
  const entry = meta[tag] as { Value?: unknown[] } | undefined;
  if (!Array.isArray(entry?.Value)) return null;
  const nums = entry.Value.map((v) => Number(v)).filter((n) => Number.isFinite(n));
  return nums.length > 0 ? nums : null;
}

function readStrFirst(meta: Record<string, unknown>, tag: string): string | null {
  const entry = meta[tag] as { Value?: unknown[] } | undefined;
  if (!Array.isArray(entry?.Value) || entry.Value.length === 0) return null;
  const val = entry.Value[0];
  return typeof val === 'string' && val.trim() ? val.trim() : null;
}

export function extractFrameGeometries(
  metaList: Record<string, unknown>[],
  fallbackRows: number,
  fallbackCols: number,
  fallbackRowSpacing: number,
  fallbackColSpacing: number,
): Record<string, SliceGeometry> {
  const map: Record<string, SliceGeometry> = {};
  for (const meta of metaList) {
    const sop = readStrFirst(meta, '00080018');
    if (!sop) continue;
    const ippArr = readNumArray(meta, '00200032');
    const iopArr = readNumArray(meta, '00200037');
    const psArr = readNumArray(meta, '00280030');
    const rowsArr = readNumArray(meta, '00280010');
    const colsArr = readNumArray(meta, '00280011');
    const ipp: [number, number, number] =
      ippArr && ippArr.length >= 3 ? [ippArr[0], ippArr[1], ippArr[2]] : [0, 0, 0];
    const iop: [number, number, number, number, number, number] =
      iopArr && iopArr.length >= 6
        ? [iopArr[0], iopArr[1], iopArr[2], iopArr[3], iopArr[4], iopArr[5]]
        : [1, 0, 0, 0, 1, 0];
    const rowSpacingMm = psArr && psArr[0] > 0 ? psArr[0] : Math.max(fallbackRowSpacing, 1e-3);
    const colSpacingMm =
      psArr && psArr.length >= 2 && psArr[1] > 0
        ? psArr[1]
        : psArr && psArr[0] > 0
          ? psArr[0]
          : Math.max(fallbackColSpacing, 1e-3);
    map[sop] = {
      ipp,
      iop,
      rowSpacingMm,
      colSpacingMm,
      rows: rowsArr && rowsArr[0] > 0 ? rowsArr[0] : Math.max(fallbackRows, 1),
      cols: colsArr && colsArr[0] > 0 ? colsArr[0] : Math.max(fallbackCols, 1),
    };
  }
  return map;
}

