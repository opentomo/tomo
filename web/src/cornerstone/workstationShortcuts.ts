export interface ShortcutContext {
  viewMode: 'stack' | 'mpr' | 'vr' | 'compare';
  isVolumetric: boolean;
  hasSegmentations: boolean;
  hasOpenDrawer: boolean;
  presetCount: number;
  canCine?: boolean;
}

export type WorkstationAction =
  | { type: 'sliceDelta'; delta: -1 | 1 }
  | { type: 'presetIndex'; index: number }
  | { type: 'resetView' }
  | { type: 'toggleViewMode' }
  | { type: 'toggleSegOverlay' }
  | { type: 'toggleHeaderInspector' }
  | { type: 'toggleCine' }
  | { type: 'toggleHistogram' }
  | { type: 'toggleShortcutsHelp' }
  | { type: 'closeDrawer' };

export const WORKSTATION_SHORTCUTS: ReadonlyArray<{
  keys: readonly string[];
  label: string;
  scope: string;
}> = [
  { keys: ['[', 'K'], label: 'Previous slice', scope: '2D Stack / Compare' },
  { keys: [']', 'J'], label: 'Next slice', scope: '2D Stack / Compare' },
  { keys: ['P'], label: 'Play or pause Cine loop', scope: 'Multi-slice 2D Stack / Compare' },
  { keys: ['I'], label: 'Toggle Intensity / HU Histogram', scope: '2D Stack / Compare' },
  { keys: ['1', '–', '5'], label: 'Apply W/L window preset', scope: 'Viewport' },
  { keys: ['R'], label: 'Reset W/L and camera pan/zoom', scope: 'Viewport' },
  { keys: ['M'], label: 'Toggle 2D Stack / 3D MPR', scope: 'Volumetric series' },
  { keys: ['S'], label: 'Toggle DICOM SEG overlay', scope: 'Series with SEG' },
  { keys: ['H'], label: 'Toggle DICOM Header Inspector', scope: 'Active slice' },
  { keys: ['Q'], label: 'Open SQL Explorer', scope: 'Global' },
  { keys: ['?'], label: 'Show or hide Keyboard Shortcuts', scope: 'Global' },
  { keys: ['Esc'], label: 'Close open drawer or dialog', scope: 'Global' },
];

export function isEditableEventTarget(target: EventTarget | null): boolean {
  if (!target || typeof target !== 'object') {
    return false;
  }
  const el = target as {
    tagName?: string;
    isContentEditable?: boolean;
    closest?: (selector: string) => unknown;
  };
  if (el.isContentEditable) {
    return true;
  }
  const tag = typeof el.tagName === 'string' ? el.tagName.toUpperCase() : '';
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') {
    return true;
  }
  if (typeof el.closest === 'function') {
    if (el.closest('dialog[open]') || el.closest('[contenteditable="true"]')) {
      return true;
    }
  }
  return false;
}

export function resolveWorkstationShortcut(
  key: string,
  modifiers: { ctrlKey?: boolean; metaKey?: boolean; altKey?: boolean },
  ctx: ShortcutContext,
): WorkstationAction | null {
  if (modifiers.ctrlKey || modifiers.metaKey || modifiers.altKey) {
    return null;
  }

  if (key === 'Escape' && ctx.hasOpenDrawer) {
    return { type: 'closeDrawer' };
  }

  if (key === '?' || key === '¿') {
    return { type: 'toggleShortcutsHelp' };
  }

  if ((key === '[' || key === 'k' || key === 'K') && (ctx.viewMode === 'stack' || ctx.viewMode === 'compare')) {
    return { type: 'sliceDelta', delta: -1 };
  }
  if ((key === ']' || key === 'j' || key === 'J') && (ctx.viewMode === 'stack' || ctx.viewMode === 'compare')) {
    return { type: 'sliceDelta', delta: 1 };
  }

  if (key >= '1' && key <= '5') {
    const idx = Number(key) - 1;
    if (idx >= 0 && idx < ctx.presetCount) {
      return { type: 'presetIndex', index: idx };
    }
    return null;
  }

  if (key === 'r' || key === 'R') {
    return { type: 'resetView' };
  }
  if ((key === 'm' || key === 'M') && ctx.isVolumetric) {
    return { type: 'toggleViewMode' };
  }
  if ((key === 's' || key === 'S') && ctx.hasSegmentations) {
    return { type: 'toggleSegOverlay' };
  }
  if (key === 'h' || key === 'H') {
    return { type: 'toggleHeaderInspector' };
  }
  if (
    (key === 'p' || key === 'P') &&
    (ctx.viewMode === 'stack' || ctx.viewMode === 'compare') &&
    (ctx.canCine ?? true)
  ) {
    return { type: 'toggleCine' };
  }
  if ((key === 'i' || key === 'I') && (ctx.viewMode === 'stack' || ctx.viewMode === 'compare')) {
    return { type: 'toggleHistogram' };
  }

  return null;
}
